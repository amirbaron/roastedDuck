//! Catalog statements: `CREATE SCHEMA`, `CREATE TABLE`, `CREATE VIEW` and `DROP`
//! (DuckDB's `PhysicalCreateSchema`, `PhysicalCreateTable`, `PhysicalCreateView`,
//! `PhysicalDrop` and the catalog methods they call).

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use roastedduck_ast::{
    CatalogType as AstCatalogType, Constraint, CreateIndexInfo, CreateInfo, CreateInfoKind, DropInfo,
    ForeignKeyType, IndexConstraintType as AstIndexConstraintType, OnCreateConflict, OnEntryNotFound,
    TableColumnType,
};
use roastedduck_catalog::{
    Catalog, CatalogEntry, CatalogType, EntryKind, IndexEntry, ReferencedDependencies, SequenceEntry,
    TableEntry, ViewEntry,
};
use roastedduck_common::{Error, Result};
use roastedduck_function::FunctionClient;
use roastedduck_planner::{ClientContext, Expression, ExpressionKind};
use roastedduck_storage::TableFilter;
use roastedduck_storage::index::art::{Art, IndexKeyExecutor, IndexKeyExpressions, IndexScanPredicate};
use roastedduck_storage::index::{
    BoundIndex, BuildOptions, IndexConstraintType, IndexTypeRegistry, SecondaryIndexSpec,
};
use roastedduck_storage::storage_info::StorageVersion;
use roastedduck_storage::{ColumnDefinition, DataTable, TableIoManager, Transaction};
use roastedduck_types::compare::CompareOp;
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId};

use super::ExecutableExpressionFilter;
use super::insert::TableCreator;
use crate::expression_executor::ExpressionExecutor;
use crate::operator::{ErasedSource, PhysicalOperator, PhysicalRef, SinkState};
use crate::{ExecutionContext, Source, SourceResult};

/// A catalog change executed by [`PhysicalDdl`].
pub trait DdlAction: Send + Sync + fmt::Debug {
    fn execute(&self, transaction: &Transaction) -> Result<()>;
}

#[derive(Debug)]
pub struct BackendCreateAction {
    pub catalog: Arc<Catalog>,
    pub client: Arc<roastedduck_function::FunctionClient>,
    pub info: CreateInfo,
}
impl DdlAction for BackendCreateAction {
    fn execute(&self, transaction: &Transaction) -> Result<()> {
        self.catalog
            .backend()
            .ok_or_else(|| Error::internal("CREATE without catalog backend"))?
            .create(&self.client, transaction, &self.info)?;
        Ok(())
    }
}
#[derive(Debug)]
pub struct BackendDropAction {
    pub catalog: Arc<Catalog>,
    pub client: Arc<roastedduck_function::FunctionClient>,
    pub info: DropInfo,
}

#[derive(Debug)]
pub struct BackendAlterAction {
    pub catalog: Arc<Catalog>,
    pub client: Arc<roastedduck_function::FunctionClient>,
    pub info: roastedduck_ast::AlterInfo,
}
impl DdlAction for BackendAlterAction {
    fn execute(&self, transaction: &Transaction) -> Result<()> {
        self.catalog
            .backend()
            .ok_or_else(|| Error::internal("ALTER without catalog backend"))?
            .alter(&self.client, transaction, &self.info)
    }
}
impl DdlAction for BackendDropAction {
    fn execute(&self, transaction: &Transaction) -> Result<()> {
        self.catalog
            .backend()
            .ok_or_else(|| Error::internal("DROP without catalog backend"))?
            .drop_entry(&self.client, transaction, &self.info)
    }
}

/// Runs a catalog change once and returns no rows.
#[derive(Debug)]
pub struct PhysicalDdl {
    name: &'static str,
    types: Vec<LogicalType>,
    action: Arc<dyn DdlAction>,
    transaction: Arc<Transaction>,
}

impl PhysicalDdl {
    pub fn new(
        name: &'static str,
        types: Vec<LogicalType>,
        action: Arc<dyn DdlAction>,
        transaction: Arc<Transaction>,
    ) -> Self {
        Self {
            name,
            types,
            action,
            transaction,
        }
    }
}

impl PhysicalOperator for PhysicalDdl {
    fn name(&self) -> &'static str {
        self.name
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[PhysicalRef] {
        &[]
    }
    fn as_source(&self) -> Option<&dyn ErasedSource> {
        Some(self)
    }
}

impl Source for PhysicalDdl {
    type Global = AtomicBool;
    type Local = ();

    fn global_source_state(&self, _: &ExecutionContext, _: Option<&SinkState>) -> Result<AtomicBool> {
        Ok(AtomicBool::new(false))
    }

    fn local_source_state(&self, _: &ExecutionContext, _: &AtomicBool) -> Result<()> {
        Ok(())
    }

    fn get_data(
        &self,
        _: &ExecutionContext,
        chunk: &mut DataChunk,
        done: &AtomicBool,
        (): &mut (),
    ) -> Result<SourceResult> {
        if !done.swap(true, Ordering::AcqRel) {
            self.action.execute(&self.transaction)?;
        }
        chunk.set_len(0);
        Ok(SourceResult::Finished)
    }
}

/// `CREATE SCHEMA`.
#[derive(Debug)]
pub struct CreateSchemaAction {
    pub catalog: Arc<Catalog>,
    pub info: CreateInfo,
}

impl DdlAction for CreateSchemaAction {
    fn execute(&self, transaction: &Transaction) -> Result<()> {
        self.catalog
            .create_schema(transaction, &self.info.schema, self.info.on_conflict)
    }
}

/// `CREATE SEQUENCE` (DuckDB's `DuckSchemaEntry::CreateSequence`).
#[derive(Debug)]
pub struct CreateSequenceAction {
    pub catalog: Arc<Catalog>,
    pub info: CreateInfo,
}

impl DdlAction for CreateSequenceAction {
    fn execute(&self, transaction: &Transaction) -> Result<()> {
        let CreateInfoKind::Sequence(sequence) = &self.info.kind else {
            return Err(Error::internal("expected a sequence"));
        };
        let mut entry = self.catalog.new_entry(
            sequence.name.clone(),
            EntryKind::Sequence(SequenceEntry::new(sequence)),
        );
        entry.temporary = self.info.temporary;
        self.catalog
            .create_entry(transaction, &self.info.schema, entry, self.info.on_conflict)?;
        Ok(())
    }
}

/// `CREATE VIEW` (DuckDB's `DuckSchemaEntry::CreateView`).
#[derive(Debug)]
pub struct CreateViewAction {
    pub catalog: Arc<Catalog>,
    pub info: CreateInfo,
}

impl DdlAction for CreateViewAction {
    fn execute(&self, transaction: &Transaction) -> Result<()> {
        let CreateInfoKind::View(view) = &self.info.kind else {
            return Err(Error::internal("expected a view"));
        };
        let mut entry = self.catalog.new_entry(
            view.view_name.clone(),
            EntryKind::View(
                ViewEntry {
                    query: (*view.query).clone(),
                    aliases: view.aliases.clone(),
                    columns: roastedduck_catalog::ViewColumns::from_info(view)?,
                    column_comments: view.column_comments.clone(),
                    sql: self.info.sql.clone(),
                    depth: roastedduck_ast::StatementDepth::default(),
                    security_type: view.security_type,
                }
                .measured(),
            ),
        );
        entry.logical_dependencies.clone_from(&self.info.dependencies.set);
        entry.dependencies = roastedduck_catalog::dependencies::manager_dependencies(
            AstCatalogType::ViewEntry,
            &self.info.dependencies.set,
        );
        entry.temporary = self.info.temporary;
        entry.tags.clone_from(&self.info.tags);
        self.catalog
            .create_entry(transaction, &self.info.schema, entry, self.info.on_conflict)?;
        Ok(())
    }
}

/// `CREATE TYPE` and `CREATE MACRO` (DuckDB's `DuckSchemaEntry::CreateType` and
/// `CreateFunction` with a `CreateMacroInfo`): the info is already bound.
#[derive(Debug)]
pub struct CreateEntryAction {
    pub catalog: Arc<Catalog>,
    pub info: CreateInfo,
}

impl DdlAction for CreateEntryAction {
    fn execute(&self, transaction: &Transaction) -> Result<()> {
        let entry = roastedduck_catalog::checkpoint::entry_from_create_info(&self.catalog, &self.info)?;
        self.catalog
            .create_entry(transaction, &self.info.schema, entry, self.info.on_conflict)?;
        Ok(())
    }
}

/// `PhysicalCreateTrigger`: creates the trigger on its table, which is in the trigger's
/// catalog and schema.
#[derive(Debug)]
pub struct CreateTriggerAction {
    pub catalog: Arc<Catalog>,
    pub info: CreateInfo,
}

impl DdlAction for CreateTriggerAction {
    fn execute(&self, transaction: &Transaction) -> Result<()> {
        self.catalog
            .create_trigger(transaction, &self.info.schema, &self.info)?;
        Ok(())
    }
}

/// The types nested in `ty`, `ty` first (DuckDB's `TypeVisitor`).
fn visit_types(ty: &LogicalType, visit: &mut dyn FnMut(&LogicalType) -> Result<()>) -> Result<()> {
    visit(ty)?;
    if let Some(child) = ty.child_type() {
        visit_types(child, visit)?;
    }
    if let Some(children) = ty.struct_children() {
        for (_, child) in children {
            visit_types(child, visit)?;
        }
    }
    Ok(())
}

/// The storage version that added VARIANT to the core (`Variant::VERSION_ADDED`).
const VARIANT_VERSION_ADDED: StorageVersion = StorageVersion::V1_5_0;

/// `CheckTypeIsSupported` (`DuckTableEntry`): a table cannot hold TYPE values, nor, in a
/// database file written with a storage version before v1.5.0, VARIANT values or, before
/// v2.0.0, aggregate states, empty STRUCTs or TUPLEs (in-memory databases use the latest version). TUPLEs are
/// stored as unnamed STRUCTs, which older engines reject; tables loaded from an older file
/// keep theirs (this check only runs for new columns).
pub(crate) fn check_type_is_supported(ty: &LogicalType, catalog: &Catalog) -> Result<()> {
    let unsupported = |what: &str, required: StorageVersion, current: StorageVersion| {
        Error::invalid_input(roastedduck_common::byte_format!(
            "{what} columns are not supported in storage versions prior to {} (database \"{}\" is using storage \
             version {})",
            required.name(false),
            catalog.name(),
            current.name(false)
        ))
    };
    visit_types(ty, &mut |ty| {
        if ty.is_aggregate_state() {
            return match catalog.storage_version() {
                Some(version) if version < StorageVersion::V2_0_0 => {
                    Err(unsupported("Aggregate state", StorageVersion::V2_0_0, version))
                }
                _ => Ok(()),
            };
        }
        match ty.id() {
            LogicalTypeId::Type => {
                return Err(Error::invalid_input(
                    "A table cannot be created with a 'TYPE' column",
                ));
            }
            LogicalTypeId::Struct => {
                if let Some(version) = catalog.storage_version()
                    && version < StorageVersion::V2_0_0
                    && ty.struct_children().is_some_and(<[_]>::is_empty)
                {
                    return Err(unsupported("Empty STRUCT", StorageVersion::V2_0_0, version));
                }
            }
            LogicalTypeId::Tuple => {
                if let Some(version) = catalog.storage_version()
                    && version < StorageVersion::V2_0_0
                {
                    return Err(unsupported("TUPLE", StorageVersion::V2_0_0, version));
                }
            }
            LogicalTypeId::Variant => {
                if let Some(version) = catalog.storage_version()
                    && version < VARIANT_VERSION_ADDED
                {
                    return Err(unsupported("VARIANT", VARIANT_VERSION_ADDED, version));
                }
            }
            _ => {}
        }
        Ok(())
    })
}

/// Creates a table's storage and catalog entry (DuckDB's `DuckSchemaEntry::CreateTable`
/// with the `DuckTableEntry` constructor), for `CREATE TABLE [AS]`.
#[derive(Debug)]
pub struct CatalogTableCreator {
    pub catalog: Arc<Catalog>,
    pub schema: roastedduck_ast::SchemaKey,
    pub info: CreateInfo,
    pub io: Arc<TableIoManager>,
    /// For `CREATE OR REPLACE TABLE`, what the tables the replaced table's foreign keys
    /// reference keep once it is dropped ([`replaced_table_references`]).
    pub replaced: Vec<ReferencedDependencies>,
}

impl TableCreator for CatalogTableCreator {
    fn create(&self, transaction: &Transaction) -> Result<Option<Arc<DataTable>>> {
        let CreateInfoKind::Table(table) = &self.info.kind else {
            return Err(Error::internal("expected a table"));
        };
        // `Catalog::SupportsCreateTable`.
        let unsupported = if !table.partition_keys.is_empty() {
            Some("PARTITIONED BY")
        } else if !table.sort_keys.is_empty() {
            Some("SORTED BY")
        } else if !table.options.is_empty() {
            Some("WITH clause")
        } else {
            None
        };
        if let Some(clause) = unsupported {
            return Err(Error::catalog(roastedduck_common::byte_format!(
                "{clause} is not supported for tables in a duckdb catalog"
            )));
        }
        let mut entry = TableEntry::from_create_info(table);
        let physical = || {
            table
                .columns
                .columns
                .iter()
                .filter(|c| c.category != TableColumnType::Generated)
        };
        for column in physical() {
            check_type_is_supported(&column.logical_type, &self.catalog)?;
        }
        let columns: Vec<ColumnDefinition> = physical()
            .map(|c| {
                ColumnDefinition::new(c.name.clone(), c.logical_type.clone()).with_compression(
                    roastedduck_storage::compression::CompressionType::from_u8(c.compression_type as u8)
                        .unwrap_or(roastedduck_storage::compression::CompressionType::Auto),
                )
            })
            .collect();
        let storage = DataTable::new(
            Arc::clone(&self.io),
            self.schema.clone(),
            table.table.clone(),
            columns,
        );
        // The indexes of the UNIQUE, PRIMARY KEY and FOREIGN KEY constraints.
        for (i, constraint) in table.constraints.iter().enumerate() {
            match constraint {
                Constraint::Unique(unique) => {
                    let keys = unique_keys(&entry, unique)?;
                    let kind = if unique.is_primary_key {
                        IndexConstraintType::Primary
                    } else {
                        IndexConstraintType::Unique
                    };
                    storage.add_constraint_index(kind, &keys, i)?;
                }
                Constraint::ForeignKey(fk)
                    if matches!(
                        fk.fk_type,
                        ForeignKeyType::FkTypeForeignKeyTable | ForeignKeyType::FkTypeSelfReferenceTable
                    ) =>
                {
                    let keys: Vec<usize> = fk.fk_keys.iter().map(|k| k.0 as usize).collect();
                    storage.add_constraint_index(IndexConstraintType::Foreign, &keys, i)?;
                }
                _ => {}
            }
        }
        entry.storage = Some(Arc::clone(&storage));
        let name = table.table.clone();
        let mut catalog_entry = self.catalog.new_entry(name.clone(), EntryKind::Table(entry));
        // The tables the foreign keys reference (`FindForeignKeyInformation`), which the
        // table depends on and which learn about it (`AlterForeignKeyInfo`).
        let alters = roastedduck_catalog::dependencies::foreign_key_alters(
            self.catalog.name(),
            &self.schema,
            &name,
            &table.constraints,
            roastedduck_ast::AlterForeignKeyType::AftAdd,
        );
        let referenced = alters.iter().filter_map(|alter| {
            let parent =
                self.catalog
                    .get_entry(transaction, CatalogType::Table, &self.schema, &alter.name)?;
            Some(roastedduck_ast::LogicalDependency::on_entry(
                &*self.catalog.name(),
                AstCatalogType::TableEntry,
                self.schema.clone(),
                parent.name().clone(),
            ))
        });
        let (stored, manager) = roastedduck_catalog::dependencies::created_table_dependencies(
            &self.info.dependencies.set,
            referenced.collect::<Vec<_>>(),
        );
        catalog_entry.logical_dependencies = stored;
        catalog_entry.dependencies = manager;
        catalog_entry.temporary = self.info.temporary;
        let created = self.catalog.create_entry_replacing(
            transaction,
            &self.schema,
            catalog_entry,
            self.info.on_conflict,
            &self.replaced,
        )?;
        if !created {
            return Ok(None);
        }
        for alter in &alters {
            self.catalog.alter_foreign_key(Some(transaction), alter, None)?;
        }
        Ok(Some(storage))
    }
}

/// The physical key columns of a UNIQUE constraint of a new table.
fn unique_keys(entry: &TableEntry, unique: &roastedduck_ast::UniqueConstraint) -> Result<Vec<usize>> {
    if unique.index.0 != u64::MAX {
        return entry
            .logical_to_physical(unique.index.0 as usize)
            .map(|p| vec![p])
            .ok_or_else(|| Error::internal("UNIQUE constraint on a generated column"));
    }
    unique
        .columns
        .iter()
        .map(|name| {
            entry
                .column(name)
                .and_then(|(logical, _)| entry.logical_to_physical(logical))
                .ok_or_else(|| Error::internal("UNIQUE constraint on an unknown column"))
        })
        .collect()
}

/// A DDL statement with nothing to do (`DROP ... IF EXISTS` of an entry in a catalog that
/// is not attached).
#[derive(Debug)]
pub struct NoAction;

impl DdlAction for NoAction {
    fn execute(&self, _transaction: &Transaction) -> Result<()> {
        Ok(())
    }
}

/// `DROP` (DuckDB's `PhysicalDrop` / `DuckSchemaEntry::DropEntry`).
#[derive(Debug)]
pub struct DropAction {
    pub catalog: Arc<Catalog>,
    pub info: DropInfo,
    /// For a dropped table, the dependencies the tables its foreign keys reference store
    /// once they lose the reference ([`dropped_table_references`]), by table name.
    pub referenced_dependencies: Vec<ReferencedDependencies>,
}

/// The dependencies the tables the foreign keys of the table `info` drops reference store
/// once they lose the reference: `DropForeignKeyConstraint` binds each of them again
/// (`rebind_table_dependencies`), defaults included (`AlterBindMode::BIND_ON_ALTER`).
pub fn dropped_table_references(
    client: &Arc<ClientContext>,
    catalog: &Catalog,
    transaction: &Transaction,
    info: &DropInfo,
) -> Result<Vec<ReferencedDependencies>> {
    if info.catalog_type != AstCatalogType::TableEntry {
        return Ok(Vec::new());
    }
    replaced_table_references(client, catalog, transaction, &info.schema, &info.name)
}

/// [`dropped_table_references`] of the table `name` of `schema`, if there is one: the
/// table `DROP TABLE` or `CREATE OR REPLACE TABLE` drops.
pub fn replaced_table_references(
    client: &Arc<ClientContext>,
    catalog: &Catalog,
    transaction: &Transaction,
    schema: &roastedduck_ast::SchemaKey,
    name: &[u8],
) -> Result<Vec<ReferencedDependencies>> {
    let Some(existing) = catalog.get_entry(transaction, CatalogType::Table, schema, name) else {
        return Ok(Vec::new());
    };
    let EntryKind::Table(table) = &existing.kind else {
        return Ok(Vec::new());
    };
    let mut result = Vec::new();
    for constraint in &table.constraints {
        let Constraint::ForeignKey(fk) = constraint else {
            continue;
        };
        if fk.fk_type != ForeignKeyType::FkTypeForeignKeyTable {
            continue;
        }
        let Some(parent) = catalog.get_entry(transaction, CatalogType::Table, schema, &fk.table) else {
            continue;
        };
        let EntryKind::Table(parent_table) = &parent.kind else {
            continue;
        };
        let dependencies = roastedduck_planner::rebind_table_dependencies(
            client,
            &catalog.name(),
            schema,
            parent.name(),
            parent_table,
            parent.temporary,
            false,
            true,
        )?;
        result.push((parent.name().clone(), dependencies));
    }
    Ok(result)
}

impl DdlAction for DropAction {
    fn execute(&self, transaction: &Transaction) -> Result<()> {
        let info = &self.info;
        let if_exists = info.if_not_found == OnEntryNotFound::ReturnNull;
        if info.catalog_type == AstCatalogType::TriggerEntry {
            // `PhysicalDrop`: triggers are dropped through their table.
            let Some(roastedduck_ast::ExtraDropInfo::Trigger(extra)) = info.extra_drop_info.as_deref() else {
                return Err(Error::internal(
                    "DROP TRIGGER: missing extra_drop_info (expected ExtraDropTriggerInfo)",
                ));
            };
            let base_table = extra
                .base_table
                .as_deref()
                .ok_or_else(|| Error::internal("DROP TRIGGER: ExtraDropTriggerInfo has no base_table"))?;
            let table = roastedduck_catalog::base_table_name(base_table)?;
            if !self
                .catalog
                .drop_trigger(transaction, &info.schema, &table, &info.name)?
                && !if_exists
            {
                return Err(Error::catalog(roastedduck_common::byte_format!(
                    "Trigger with name {} does not exist on table {}",
                    roastedduck_types::identifier::write_quoted_bytes(&info.name, b'"'),
                    roastedduck_types::identifier::write_quoted_bytes(&table, b'"')
                )));
            }
            return Ok(());
        }
        let ty = match info.catalog_type {
            AstCatalogType::SchemaEntry => CatalogType::Schema,
            AstCatalogType::TableEntry => CatalogType::Table,
            AstCatalogType::ViewEntry => CatalogType::View,
            AstCatalogType::SequenceEntry => CatalogType::Sequence,
            AstCatalogType::MacroEntry => CatalogType::Macro,
            AstCatalogType::TableMacroEntry => CatalogType::TableMacro,
            AstCatalogType::IndexEntry => CatalogType::Index,
            AstCatalogType::TypeEntry => CatalogType::Type,
            other => {
                return Err(Error::not_implemented(roastedduck_common::byte_format!(
                    "DROP {}",
                    other.name()
                )));
            }
        };
        // A table's foreign keys stop referencing their tables there
        // (`DropEntryInternal`), as when `CREATE OR REPLACE TABLE` replaces it.
        self.catalog.drop_entry_referencing(
            transaction,
            ty,
            &info.schema,
            &info.name,
            info.cascade,
            if_exists,
            false,
            &self.referenced_dependencies,
        )
    }
}

/// Evaluates the key expressions of an expression index over table chunks.
#[derive(Debug)]
struct IndexExpressionExecutor {
    executor: std::sync::Mutex<ExpressionExecutor>,
    /// The stack evaluating the keys takes: an index stored with keys of any depth is
    /// evaluated by whatever statement or checkpoint touches its table.
    stack: usize,
    names: Vec<roastedduck_common::ByteString>,
    /// The key expressions, with the physical numbers of their columns.
    keys: Vec<Expression>,
    /// The single key expression with its column read as `BOUND_REF #0`, the form of
    /// a pushed-down expression filter; `None` for compound keys or keys over several
    /// columns.
    scan_key: Option<Expression>,
}

impl IndexExpressionExecutor {
    /// Copying and walking the keys recurses along them: on the stack they take.
    fn new(expressions: &[Expression]) -> Self {
        let stack = roastedduck_planner::PlanDepth::of_expressions(expressions).stack_size();
        roastedduck_common::stack::grow_to(stack, || Self {
            executor: std::sync::Mutex::new(ExpressionExecutor::new(expressions.to_vec())),
            stack,
            names: expressions.iter().map(Expression::name).collect(),
            keys: expressions.to_vec(),
            scan_key: match expressions {
                [expression] => single_column_key(expression),
                _ => None,
            },
        })
    }
}

/// `expression` with its column references renumbered to `#0`, if it reads exactly one
/// column (`TryScanIndex` rebinds the index expression to the scanned column).
fn single_column_key(expression: &Expression) -> Option<Expression> {
    fn collect(expression: &Expression, columns: &mut Vec<u64>) {
        if let ExpressionKind::Reference(reference) = &expression.kind
            && !columns.contains(&reference.index)
        {
            columns.push(reference.index);
        }
        for child in expression.children() {
            collect(child, columns);
        }
    }
    fn renumber(expression: &mut Expression) {
        if let ExpressionKind::Reference(reference) = &mut expression.kind {
            reference.index = 0;
        }
        expression.for_each_child_mut(renumber);
    }
    let mut columns = Vec::new();
    collect(expression, &mut columns);
    if columns.len() != 1 {
        return None;
    }
    let mut key = expression.clone();
    renumber(&mut key);
    Some(key)
}

/// The comparison of an index scan for a comparison expression type.
fn scan_compare_op(expression_type: roastedduck_planner::ExpressionType) -> Option<CompareOp> {
    use roastedduck_planner::ExpressionType as T;
    Some(match expression_type {
        T::CompareEqual | T::CompareNotDistinctFrom => CompareOp::Equal,
        T::CompareLessthan => CompareOp::LessThan,
        T::CompareLessthanorequalto => CompareOp::LessThanOrEqual,
        T::CompareGreaterthan => CompareOp::GreaterThan,
        T::CompareGreaterthanorequalto => CompareOp::GreaterThanOrEqual,
        _ => return None,
    })
}

/// `FlipComparisonExpression`: the comparison with its sides swapped.
fn flip_compare_op(op: CompareOp) -> CompareOp {
    match op {
        CompareOp::LessThan => CompareOp::GreaterThan,
        CompareOp::LessThanOrEqual => CompareOp::GreaterThanOrEqual,
        CompareOp::GreaterThan => CompareOp::LessThan,
        CompareOp::GreaterThanOrEqual => CompareOp::LessThanOrEqual,
        other => other,
    }
}

impl IndexKeyExecutor for IndexExpressionExecutor {
    fn execute(&self, table_chunk: &DataChunk) -> Result<DataChunk> {
        roastedduck_common::stack::grow_to(self.stack, || {
            let mut keys = DataChunk::default();
            self.executor
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .execute(table_chunk, &mut keys)?;
            Ok(keys)
        })
    }

    fn names(&self) -> &[roastedduck_common::ByteString] {
        &self.names
    }

    fn matches_expression(&self, expression: &dyn std::any::Any) -> bool {
        expression
            .downcast_ref::<Expression>()
            .is_some_and(|expression| matches!(&self.keys[..], [key] if key.equals(expression)))
    }

    /// `ExpressionExecutor`s belong to a thread, as each of DuckDB's projections has its own.
    fn for_thread(&self) -> Option<Arc<dyn IndexKeyExecutor>> {
        Some(Arc::new(Self::new(&self.keys)))
    }

    /// `ART::TryInitializeScan` with the filter's `ToExpression`: a comparison of the key
    /// expression with a constant.
    fn scan_predicates(&self, filter: &TableFilter) -> Option<Vec<IndexScanPredicate>> {
        let key = self.scan_key.as_ref()?;
        let TableFilter::Expression(filter) = filter else {
            return None;
        };
        let expression = filter
            .as_any()
            .downcast_ref::<ExecutableExpressionFilter>()
            .map(ExecutableExpressionFilter::expression)?;
        let ExpressionKind::Comparison(comparison) = &expression.kind else {
            return None;
        };
        let op = scan_compare_op(expression.expression_type)?;
        let (op, constant) = match (&comparison.left.kind, &comparison.right.kind) {
            (_, ExpressionKind::Constant(constant)) if comparison.left.equals(key) => (op, constant),
            (ExpressionKind::Constant(constant), _) if comparison.right.equals(key) => {
                (flip_compare_op(op), constant)
            }
            _ => return None,
        };
        if constant.value.is_null() {
            return None;
        }
        Some(vec![IndexScanPredicate::Single {
            op,
            value: constant.value.clone(),
        }])
    }
}

/// `CREATE INDEX` (DuckDB's `PhysicalCreateIndex` with the ART build): builds the index
/// over the table's rows, adds it to the table and creates its catalog entry.
#[derive(Debug)]
pub struct CreateIndexAction {
    pub catalog: Arc<Catalog>,
    pub client: Arc<FunctionClient>,
    pub info: CreateInfo,
    pub table: Arc<CatalogEntry>,
    /// The key expressions over the table's physical columns.
    pub expressions: Vec<Expression>,
}

/// An empty ART of index `index` over `storage` whose keys are `expressions` over the
/// table's physical columns (`IndexType::create_instance` of the ART).
fn index_art(storage: &DataTable, index: &CreateIndexInfo, expressions: &[Expression]) -> Result<Art> {
    let constraint = index_constraint(index);
    let references: Option<Vec<usize>> = expressions
        .iter()
        .map(|expression| match &expression.kind {
            ExpressionKind::Reference(reference) => usize::try_from(reference.index).ok(),
            _ => None,
        })
        .collect();
    if let Some(columns) = references {
        return storage.new_art(&index.name, constraint, &columns);
    }
    let columns: Vec<usize> = index
        .column_ids
        .iter()
        .filter_map(|&c| usize::try_from(c).ok())
        .collect();
    let key_types = expressions.iter().map(|e| e.return_type.clone()).collect();
    let executor = IndexExpressionExecutor::new(expressions);
    storage.new_art_with_expressions(
        &index.name,
        constraint,
        &columns,
        key_types,
        IndexKeyExpressions::Custom(Arc::new(executor)),
    )
}

/// The index types of this database besides the ART.
fn index_types(client: &FunctionClient) -> Option<Arc<IndexTypeRegistry>> {
    client
        .object_cache()
        .and_then(|cache| IndexTypeRegistry::from_cache(&cache))
}

pub(crate) fn build_options(client: &FunctionClient) -> BuildOptions {
    BuildOptions {
        scheduler: client.scheduler(),
        interrupt: client.interrupt_flag(),
    }
}

/// What a secondary index of index `index` over `storage` is made from. Its keys are
/// `expressions` over the table's physical columns.
fn secondary_index_spec(
    storage: &DataTable,
    index: &CreateIndexInfo,
    expressions: &[Expression],
) -> Result<SecondaryIndexSpec> {
    let references: Option<Vec<usize>> = expressions
        .iter()
        .map(|expression| match &expression.kind {
            ExpressionKind::Reference(reference) => usize::try_from(reference.index).ok(),
            _ => None,
        })
        .collect();
    let key_expressions = if references.is_some() {
        IndexKeyExpressions::Columns(expressions.iter().map(Expression::name).collect())
    } else {
        IndexKeyExpressions::Custom(Arc::new(IndexExpressionExecutor::new(expressions)))
    };
    let column_ids = references.map_or_else(
        || {
            index
                .column_ids
                .iter()
                .map(|&column| usize::try_from(column).map_err(|_| Error::binder("invalid index column")))
                .collect::<Result<Vec<_>>>()
        },
        Ok,
    )?;
    Ok(SecondaryIndexSpec {
        name: index.name.clone(),
        constraint: index_constraint(index),
        column_ids,
        key_types: expressions
            .iter()
            .map(|expression| expression.return_type.clone())
            .collect(),
        expressions: key_expressions,
        options: index.options.clone(),
        blocks: storage.index_blocks(),
        estimated_rows: storage.total_rows() as usize,
    })
}

fn index_constraint(index: &CreateIndexInfo) -> IndexConstraintType {
    match index.constraint_type {
        AstIndexConstraintType::Unique => IndexConstraintType::Unique,
        AstIndexConstraintType::Primary => IndexConstraintType::Primary,
        AstIndexConstraintType::Foreign => IndexConstraintType::Foreign,
        AstIndexConstraintType::None => IndexConstraintType::None,
    }
}

/// Binds the indexes of table `entry` that were read from storage and not bound yet,
/// building each from the table's rows (DuckDB's `DataTableInfo::BindIndexes` with
/// `IndexBinder::BindIndex`). Called before a statement changes the table.
pub fn bind_table_indexes(client: &Arc<ClientContext>, entry: &Arc<CatalogEntry>) -> Result<()> {
    bind_table_indexes_with_intent(client, entry, IndexBindIntent::Mutation)
}

/// Internal binding policy: reading rows does not require decoding every index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexBindIntent {
    /// A read that uses the indexes of one type.
    Read(&'static str),
    Mutation,
    Checkpoint,
}

/// Bind supported persisted indexes, rejecting unsupported write/checkpoint paths.
pub fn bind_table_indexes_with_intent(
    client: &Arc<ClientContext>,
    entry: &Arc<CatalogEntry>,
    intent: IndexBindIntent,
) -> Result<()> {
    let EntryKind::Table(table) = &entry.kind else {
        return Ok(());
    };
    let Some(storage) = &table.storage else {
        return Ok(());
    };
    // DuckDB binds its stored indexes before a statement changes the table and before
    // an explicit checkpoint (a read marks them where it would try an index scan).
    if !matches!(intent, IndexBindIntent::Read(_)) {
        storage.indexes().mark_bound();
    }
    if !storage.indexes().has_unbound() {
        return Ok(());
    }
    storage.indexes().bind_matching(
        &|unbound| match intent {
            IndexBindIntent::Read(index_type) => unbound.index_type().eq_ignore_ascii_case(index_type),
            IndexBindIntent::Mutation | IndexBindIntent::Checkpoint => true,
        },
        &mut |unbound| {
        let Some(info) = unbound.create_info().downcast_ref::<CreateInfo>() else {
            return Err(Error::internal("unbound index without a CreateInfo"));
        };
        let CreateInfoKind::Index(index) = &info.kind else {
            return Err(Error::internal("unbound index without a CreateIndexInfo"));
        };
        let secondary = !unbound.index_type().eq_ignore_ascii_case("ART");
        let registry = index_types(&client.function_client)
            .filter(|registry| registry.contains(unbound.index_type()));
        if secondary && registry.is_none() {
            if intent == IndexBindIntent::Checkpoint {
                return Err(Error::not_implemented(roastedduck_common::byte_format!(
                    "Cannot bind persisted index '{}' of type '{}'; the index remains unbound.",
                    unbound.name(), unbound.index_type()
                )));
            }
            return Err(Error::new_bytes(
                roastedduck_common::ErrorKind::MissingExtension,
                roastedduck_common::byte_format!(
                    "Cannot bind index \"{}\", unknown index type '{}'. You need to load the extension that provides this index type before table \"{}\" can be modified.",
                    index.table,
                    unbound.index_type(),
                    index.table
                ),
            ));
        }
        let expressions = roastedduck_planner::bind_index_expressions(Arc::clone(client), entry, index)?;
        // The keys are copied, walked, evaluated and dropped on the stack they take.
        let stack = roastedduck_planner::PlanDepth::of_expressions(&expressions).stack_size();
        roastedduck_common::stack::grow_to(stack, move || {
            let mut bound = match registry {
                Some(registry) if secondary => {
                    let spec = secondary_index_spec(storage, index, &expressions)?;
                    registry.create(unbound.index_type(), spec)?
                }
                _ => index_art(storage, index, &expressions)?.into(),
            };
            // The index holds the latest committed rows, like the stored one plus the
            // replayed changes (`ApplyBufferedReplays`).
            if !storage.restore_unbound_index(&mut bound, unbound)? {
                let options = build_options(&client.function_client);
                storage.build_bound_index(&Transaction::system(), &mut bound, false, &options)?;
            }
            drop(expressions);
            Ok(bound)
        })
    })
}

impl CreateIndexAction {
    /// Whether the index exists already, which is an error unless the statement says
    /// `IF NOT EXISTS`. DuckDB checks before it plans the build (`CreatePlan(LogicalCreateIndex
    /// &)`) and again when the build finishes (`PhysicalCreateIndex::Finalize`).
    pub fn exists(&self, transaction: &Transaction) -> Result<bool> {
        let index = self.index()?;
        if self
            .catalog
            .get_entry(transaction, CatalogType::Index, &self.info.schema, &index.name)
            .is_none()
        {
            return Ok(false);
        }
        if self.info.on_conflict == OnCreateConflict::IgnoreOnConflict {
            return Ok(true);
        }
        Err(Error::catalog(roastedduck_common::byte_format!(
            "Index with name \"{}\" already exists!",
            index.name
        )))
    }

    /// Fails if the statement is wrong. DuckDB finds out when it plans the build.
    pub fn check(&self) -> Result<()> {
        if self
            .expressions
            .iter()
            .any(|expression| !expression.is_consistent() || expression.requires_rebind())
        {
            return Err(Error::binder(
                "Index keys cannot contain expressions with side effects.",
            ));
        }
        let index = self.index()?;
        if !is_secondary(index) {
            return Ok(());
        }
        let registry = index_types(&self.client)
            .filter(|types| types.contains(&index.index_type_name))
            .ok_or_else(|| {
                Error::binder(roastedduck_common::byte_format!(
                    "Unknown index type: {}",
                    index.index_type_name
                ))
            })?;
        registry.check(
            &index.index_type_name,
            &secondary_index_spec(self.storage()?, index, &self.expressions)?,
            self.client.settings().as_deref(),
        )
    }

    fn index(&self) -> Result<&CreateIndexInfo> {
        match &self.info.kind {
            CreateInfoKind::Index(index) => Ok(index),
            _ => Err(Error::internal("expected an index")),
        }
    }

    fn storage(&self) -> Result<&Arc<DataTable>> {
        match &self.table.kind {
            EntryKind::Table(table) => table.storage.as_ref(),
            _ => None,
        }
        .ok_or_else(|| Error::binder("Indexes can only be created on DuckDB tables."))
    }

    fn empty_index(&self) -> Result<BoundIndex> {
        let (index, storage) = (self.index()?, self.storage()?);
        if !is_secondary(index) {
            return Ok(index_art(storage, index, &self.expressions)?.into());
        }
        index_types(&self.client)
            .ok_or_else(|| Error::internal("missing index type registry"))?
            .create(
                &index.index_type_name,
                secondary_index_spec(storage, index, &self.expressions)?,
            )
    }
}

fn is_secondary(index: &CreateIndexInfo) -> bool {
    !index.index_type_name.is_empty() && !index.index_type_name.eq_ignore_ascii_case("ART")
}

impl DdlAction for CreateIndexAction {
    fn execute(&self, transaction: &Transaction) -> Result<()> {
        let index = self.index()?;
        if self.exists(transaction)? {
            return Ok(());
        }
        let schema = &self.info.schema;
        let storage = self.storage()?;
        let bound = self.empty_index()?;
        let mut entry = self.catalog.new_entry(
            index.name.clone(),
            EntryKind::Index(IndexEntry {
                info: index.clone(),
                schema: schema.clone(),
                storage: Some(Arc::clone(storage.info())),
                sql: self.info.sql.clone(),
            }),
        );
        entry.temporary = self.info.temporary;
        entry.logical_dependencies = roastedduck_catalog::dependencies::created_index_dependencies(
            &self.info.dependencies.set,
            roastedduck_ast::LogicalDependency::on_entry(
                &*self.catalog.name(),
                AstCatalogType::TableEntry,
                schema.clone(),
                self.table.name().clone(),
            ),
        );
        entry.dependencies = roastedduck_catalog::dependencies::manager_dependencies(
            AstCatalogType::IndexEntry,
            &entry.logical_dependencies,
        );
        let oid = entry.oid;
        storage.create_catalog_index(transaction, bound, oid, &build_options(&self.client))?;
        let result = self
            .catalog
            .create_entry(transaction, schema, entry, self.info.on_conflict);
        if !matches!(result, Ok(true)) {
            storage
                .indexes()
                .remove_id(roastedduck_storage::index::IndexId::Catalog(oid));
        }
        result?;
        Ok(())
    }
}
