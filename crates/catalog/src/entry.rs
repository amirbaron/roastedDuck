use std::sync::Arc;

use roastedduck_ast::{MacroFunction, ParsedExpression, SchemaKey, SelectStatement};
use roastedduck_function::{AggregateFunctionSet, ScalarFunctionSet, TableFunctionSet};
use roastedduck_types::LogicalType;

use crate::CatalogSet;

/// The kind of a catalog entry (DuckDB's `CatalogType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CatalogType {
    Schema,
    Table,
    View,
    Index,
    Sequence,
    Type,
    Collation,
    ScalarFunction,
    AggregateFunction,
    /// `WINDOW_FUNCTION_ENTRY`.
    WindowFunction,
    TableFunction,
    PragmaFunction,
    CopyFunction,
    Macro,
    TableMacro,
    /// A trigger, kept in the set of its table (`TRIGGER_ENTRY`).
    Trigger,
}

impl CatalogType {
    /// The serialized catalog type (DuckDB's `CatalogType` enum).
    pub const fn to_ast(self) -> roastedduck_ast::CatalogType {
        use roastedduck_ast::CatalogType as A;
        match self {
            Self::Schema => A::SchemaEntry,
            Self::Table => A::TableEntry,
            Self::View => A::ViewEntry,
            Self::Index => A::IndexEntry,
            Self::Sequence => A::SequenceEntry,
            Self::Type => A::TypeEntry,
            Self::Collation => A::CollationEntry,
            Self::ScalarFunction => A::ScalarFunctionEntry,
            Self::AggregateFunction => A::AggregateFunctionEntry,
            Self::WindowFunction => A::WindowFunctionEntry,
            Self::TableFunction => A::TableFunctionEntry,
            Self::PragmaFunction => A::PragmaFunctionEntry,
            Self::CopyFunction => A::CopyFunctionEntry,
            Self::Macro => A::MacroEntry,
            Self::TableMacro => A::TableMacroEntry,
            Self::Trigger => A::TriggerEntry,
        }
    }

    /// The catalog type of a serialized one (`None` for types without entries here).
    pub const fn from_ast(ty: roastedduck_ast::CatalogType) -> Option<Self> {
        use roastedduck_ast::CatalogType as A;
        Some(match ty {
            A::SchemaEntry => Self::Schema,
            A::TableEntry => Self::Table,
            A::ViewEntry => Self::View,
            A::IndexEntry => Self::Index,
            A::SequenceEntry => Self::Sequence,
            A::TypeEntry => Self::Type,
            A::CollationEntry => Self::Collation,
            A::ScalarFunctionEntry => Self::ScalarFunction,
            A::AggregateFunctionEntry => Self::AggregateFunction,
            A::WindowFunctionEntry => Self::WindowFunction,
            A::TableFunctionEntry => Self::TableFunction,
            A::PragmaFunctionEntry => Self::PragmaFunction,
            A::CopyFunctionEntry => Self::CopyFunction,
            A::MacroEntry => Self::Macro,
            A::TableMacroEntry => Self::TableMacro,
            A::TriggerEntry => Self::Trigger,
            _ => return None,
        })
    }

    /// The name DuckDB uses in messages (`CatalogTypeToString`).
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Schema => "Schema",
            Self::Table => "Table",
            Self::View => "View",
            Self::Index => "Index",
            Self::Sequence => "Sequence",
            Self::Type => "Type",
            Self::Collation => "Collation",
            Self::ScalarFunction => "Scalar Function",
            Self::AggregateFunction => "Aggregate Function",
            Self::WindowFunction => "Window Function",
            Self::TableFunction => "Table Function",
            Self::PragmaFunction => "Pragma Function",
            Self::CopyFunction => "Copy Function",
            Self::Macro => "Macro Function",
            Self::TableMacro => "Table Macro Function",
            Self::Trigger => "Trigger",
        }
    }
}

/// A schema and the sets holding its objects (DuckDB's `DuckSchemaEntry`).
///
/// A schema's sets belong to its schema key ([`roastedduck_ast::schema_key`]): its name for
/// a top-level schema, its whole path for a nested one.
#[derive(Debug, Default)]
pub struct SchemaEntry {
    /// The schemas nested in this one (`DuckSchemaEntry::schemas`).
    pub schemas: Arc<CatalogSet>,
    /// Tables and views share one namespace.
    pub tables: Arc<CatalogSet>,
    /// Scalar, aggregate and window functions and macros share one namespace.
    pub functions: Arc<CatalogSet>,
    pub table_functions: Arc<CatalogSet>,
    pub pragma_functions: Arc<CatalogSet>,
    pub copy_functions: Arc<CatalogSet>,
    pub sequences: Arc<CatalogSet>,
    pub types: Arc<CatalogSet>,
    pub collations: Arc<CatalogSet>,
    pub indexes: Arc<CatalogSet>,
}

impl SchemaEntry {
    /// The empty schema of catalog `catalog` whose schema key is `schema`.
    pub fn new(catalog: &crate::CatalogName, schema: &SchemaKey) -> Self {
        let set = || Arc::new(CatalogSet::new(catalog, schema.clone()));
        Self {
            schemas: set(),
            tables: set(),
            functions: set(),
            table_functions: set(),
            pragma_functions: set(),
            copy_functions: set(),
            sequences: set(),
            types: Arc::new(CatalogSet::with_default_types(catalog, schema)),
            collations: set(),
            indexes: set(),
        }
    }
}

/// One column of a table (DuckDB's `ColumnDefinition`, catalog part).
#[derive(Clone, Debug)]
pub struct TableColumn {
    pub name: roastedduck_common::ByteString,
    pub logical_type: LogicalType,
    /// `DEFAULT expr`.
    pub default_value: Option<ParsedExpression>,
    /// `GENERATED ALWAYS AS (expr)`: the column is computed, not stored.
    pub generated: Option<ParsedExpression>,
    /// `COMMENT ON COLUMN` (NULL without one).
    pub comment: roastedduck_types::Value,
    /// `USING COMPRESSION` (`ColumnDefinition::compression_type`).
    pub compression_type: roastedduck_ast::CompressionType,
}

impl TableColumn {
    /// The storage compression the column was declared with.
    pub fn storage_compression(&self) -> roastedduck_storage::compression::CompressionType {
        roastedduck_storage::compression::CompressionType::from_u8(self.compression_type as u8)
            .unwrap_or(roastedduck_storage::compression::CompressionType::Auto)
    }
}

/// A table's definition (DuckDB's `TableCatalogEntry` / `DuckTableEntry`). Its data lives
/// in `storage`.
#[derive(Clone, Debug, Default)]
pub struct TableEntry {
    /// The columns in logical order (generated columns included).
    pub columns: Vec<TableColumn>,
    /// Columns that may not be NULL, by logical index.
    pub not_null_columns: Vec<usize>,
    /// The constraints as written (with column indexes resolved), DuckDB's
    /// `TableCatalogEntry::constraints`.
    pub constraints: Vec<roastedduck_ast::Constraint>,
    /// The table's data (`DuckTableEntry::storage`); `None` for tables of other catalogs.
    pub storage: Option<Arc<roastedduck_storage::DataTable>>,
    /// Engine-owned remote table implementation; mutually exclusive with storage.
    pub backend: Option<Arc<dyn crate::backend::TableBackend>>,
    /// The table's triggers (`DuckTableEntry::triggers`), which every version of the table
    /// shares.
    pub triggers: TableTriggers,
}

/// The set of a table's triggers (`DuckTableEntry::triggers`): a trigger is only unique
/// within its table. Every version an `ALTER` makes of the table shares it, as DuckDB hands
/// the set on to each new `DuckTableEntry`; it is created with the table's first trigger,
/// in the table's catalog and schema.
#[derive(Clone, Debug, Default)]
pub struct TableTriggers(Arc<std::sync::OnceLock<Arc<CatalogSet>>>);

impl TableTriggers {
    /// The set, if a trigger was ever created on the table.
    pub fn set(&self) -> Option<&Arc<CatalogSet>> {
        self.0.get()
    }

    /// The set, created by `create` for the table's first trigger.
    pub fn get_or_create(&self, create: impl FnOnce() -> CatalogSet) -> &Arc<CatalogSet> {
        self.0.get_or_init(|| Arc::new(create()))
    }
}

impl TableEntry {
    /// The definition of a `CREATE TABLE` (without storage).
    pub fn from_create_info(info: &roastedduck_ast::CreateTableInfo) -> Self {
        let columns = info
            .columns
            .columns
            .iter()
            .map(|column| {
                let generated = column.category == roastedduck_ast::TableColumnType::Generated;
                let expression = column.expression.as_deref().cloned();
                TableColumn {
                    name: column.name.clone(),
                    logical_type: column.logical_type.clone(),
                    default_value: if generated { None } else { expression.clone() },
                    generated: if generated { expression } else { None },
                    comment: column.comment.clone(),
                    compression_type: column.compression_type,
                }
            })
            .collect();
        let not_null_columns = info
            .constraints
            .iter()
            .filter_map(|constraint| match constraint {
                roastedduck_ast::Constraint::NotNull(not_null) => Some(not_null.index.0 as usize),
                _ => None,
            })
            .collect();
        Self {
            columns,
            not_null_columns,
            constraints: info.constraints.clone(),
            storage: None,
            backend: None,
            triggers: TableTriggers::default(),
        }
    }

    /// The column called `name` (case-insensitive), with its index.
    pub fn column(&self, name: impl AsRef<[u8]>) -> Option<(usize, &TableColumn)> {
        self.columns
            .iter()
            .enumerate()
            .find(|(_, column)| column.name.eq_ignore_ascii_case(name.as_ref()))
    }

    /// The stored (non-generated) columns as `(physical index, logical index, column)`
    /// (DuckDB's `ColumnList::Physical`).
    pub fn physical_columns(&self) -> impl Iterator<Item = (usize, usize, &TableColumn)> {
        self.columns
            .iter()
            .enumerate()
            .filter(|(_, column)| column.generated.is_none())
            .enumerate()
            .map(|(physical, (logical, column))| (physical, logical, column))
    }

    /// The physical index of logical column `logical`, if it is stored.
    pub fn logical_to_physical(&self, logical: usize) -> Option<usize> {
        self.physical_columns()
            .find(|&(_, l, _)| l == logical)
            .map(|(physical, _, _)| physical)
    }

    /// The logical index of physical column `physical`.
    pub fn physical_to_logical(&self, physical: usize) -> Option<usize> {
        self.physical_columns()
            .find(|&(p, _, _)| p == physical)
            .map(|(_, logical, _)| logical)
    }

    /// The types of the stored columns (DuckDB's `GetTypes`).
    pub fn physical_types(&self) -> Vec<LogicalType> {
        self.physical_columns()
            .map(|(_, _, column)| column.logical_type.clone())
            .collect()
    }

    /// Whether any column is generated.
    pub fn has_generated_columns(&self) -> bool {
        self.columns.iter().any(|column| column.generated.is_some())
    }
}

/// An index (DuckDB's `DuckIndexEntry`): its definition and the storage of the table
/// holding it.
#[derive(Clone, Debug)]
pub struct IndexEntry {
    /// The `CREATE INDEX` definition; `column_ids` are physical column indexes.
    pub info: roastedduck_ast::CreateIndexInfo,
    /// The key of the indexed table's schema.
    pub schema: SchemaKey,
    /// The indexed table's storage info (`IndexDataTableInfo`).
    pub storage: Option<Arc<roastedduck_storage::DataTableInfo>>,
    /// The `CREATE INDEX` statement as written (`IndexCatalogEntry::sql`).
    pub sql: roastedduck_common::ByteString,
}

/// The state of a sequence (DuckDB's `SequenceData`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SequenceData {
    /// How many values were taken.
    pub usage_count: u64,
    /// The next value.
    pub counter: i64,
    /// The value `currval` returns: the last value `nextval` returned, `None` before the
    /// first one, and for a sequence stored before v2.0.0 whose last value cannot be
    /// derived from its counter.
    pub last_value: Option<i64>,
    pub increment: i64,
    pub start_value: i64,
    pub min_value: i64,
    pub max_value: i64,
    pub cycle: bool,
}

/// A sequence (DuckDB's `SequenceCatalogEntry`). Its state is shared by every version of
/// the entry and is not transactional.
#[derive(Clone, Debug)]
pub struct SequenceEntry {
    pub data: Arc<std::sync::Mutex<SequenceData>>,
}

impl SequenceEntry {
    pub fn new(info: &roastedduck_ast::CreateSequenceInfo) -> Self {
        Self {
            data: Arc::new(std::sync::Mutex::new(SequenceData {
                usage_count: info.usage_count,
                counter: info.start_value,
                // The stored `last_value` (v2.0.0); older files derive it once loaded
                // (`derive_last_value`).
                last_value: info.last_value,
                increment: info.increment,
                start_value: info.start_value,
                min_value: info.min_value,
                max_value: info.max_value,
                cycle: info.cycle,
            })),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SequenceData> {
        self.data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A copy of the state.
    pub fn data(&self) -> SequenceData {
        *self.lock()
    }

    /// DuckDB 2.0.1's `SequenceCatalogEntry::NextValue` of the sequence called `name`.
    /// `exhausted_counter` is whether an exhausted sequence may park its counter on an int64
    /// outside its range (`GetExhaustedCounter`: not for persistent sequences of a file
    /// stored before v2.0.0, which derive the last value from the counter).
    pub fn next_value(
        &self,
        name: impl AsRef<[u8]>,
        exhausted_counter: bool,
    ) -> roastedduck_common::Result<i64> {
        let mut data = self.lock();
        Self::next_value_locked(&mut data, name.as_ref(), exhausted_counter)
    }

    fn next_value_locked(
        data: &mut SequenceData,
        name: &[u8],
        exhausted_counter: bool,
    ) -> roastedduck_common::Result<i64> {
        let result = data.counter;
        let (mut next_counter, overflow) = data.counter.overflowing_add(data.increment);
        if data.cycle {
            if overflow {
                next_counter = if data.increment < 0 {
                    data.max_value
                } else {
                    data.min_value
                };
            } else if next_counter < data.min_value {
                next_counter = data.max_value;
            } else if next_counter > data.max_value {
                next_counter = data.min_value;
            }
        } else {
            // An exhausted sequence keeps a counter outside of its range.
            let mut exhausted = result < data.min_value || result > data.max_value;
            if !exhausted && overflow {
                // The next value does not fit in an int64, so the counter moves to an
                // int64 outside of the range.
                match exhausted_counter
                    .then(|| {
                        [i64::MAX, i64::MIN]
                            .into_iter()
                            .find(|&counter| counter < data.min_value || counter > data.max_value)
                    })
                    .flatten()
                {
                    Some(counter) => next_counter = counter,
                    None => exhausted = true,
                }
            }
            if exhausted && data.increment < 0 {
                return Err(sequence_error(roastedduck_common::byte_format!(
                    "nextval: reached minimum value of sequence \"{name}\" ({})",
                    data.min_value
                )));
            }
            if exhausted {
                return Err(sequence_error(roastedduck_common::byte_format!(
                    "nextval: reached maximum value of sequence \"{name}\" ({})",
                    data.max_value
                )));
            }
        }
        data.counter = next_counter;
        data.last_value = Some(result);
        data.usage_count += 1;
        Ok(result)
    }

    /// DuckDB 2.0.1's `SequenceCatalogEntry::SetValue` (`setval`): the counter moves to
    /// `value`; with `is_called` the call then behaves like `nextval` returning `value`.
    pub fn set_value(
        &self,
        name: impl AsRef<[u8]>,
        value: i64,
        is_called: bool,
        exhausted_counter: bool,
    ) -> roastedduck_common::Result<i64> {
        let name = name.as_ref();
        let mut data = self.lock();
        if value < data.min_value || value > data.max_value {
            return Err(sequence_error(roastedduck_common::byte_format!(
                "setval: value {value} is out of bounds for sequence \"{name}\" ({}..{})",
                data.min_value,
                data.max_value
            )));
        }
        data.counter = value;
        if !is_called {
            data.usage_count += 1;
            return Ok(value);
        }
        Self::next_value_locked(&mut data, name, exhausted_counter)
    }

    /// Restores the state logged in the WAL, unless the sequence is further along
    /// already (`SequenceCatalogEntry::ReplayValue`).
    /// The value `currval` returns after loading a sequence used before but stored before
    /// v2.0.0, which did not store it (`SequenceCatalogEntry::DeriveLastValue`): the one
    /// before the counter, unless that lies outside the range (a cycle wrapped), in which
    /// case it stays unknown.
    pub fn derive_last_value(&self) {
        let mut data = self.lock();
        if data.last_value.is_some() || data.usage_count == 0 {
            return;
        }
        if let Some(last_value) = data.counter.checked_sub(data.increment)
            && (data.min_value..=data.max_value).contains(&last_value)
        {
            data.last_value = Some(last_value);
        }
    }

    /// `last_value` is the value `currval` returns, logged since storage version v2.0.0
    /// (`SequenceCatalogEntry::ReplayValue`).
    pub fn replay_value(&self, usage_count: u64, counter: i64, last_value: Option<i64>) {
        let mut data = self.lock();
        if usage_count > data.usage_count {
            data.usage_count = usage_count;
            data.counter = counter;
            data.last_value = last_value;
        }
    }

    /// An identity shared by every version of the sequence while it exists.
    pub fn key(&self) -> usize {
        Arc::as_ptr(&self.data) as usize
    }

    /// `SequenceCatalogEntry::CurrentValue`.
    pub fn current_value(&self) -> roastedduck_common::Result<i64> {
        self.lock().last_value.ok_or_else(|| {
            sequence_error("currval: sequence is not yet defined in this session".to_owned())
        })
    }
}

fn sequence_error(message: impl Into<roastedduck_common::ByteString>) -> roastedduck_common::Error {
    roastedduck_common::Error::new_bytes(
        roastedduck_common::ErrorKind::Sequence,
        message.into().into_bytes(),
    )
}

/// A view: a stored query (DuckDB's `ViewCatalogEntry`).
#[derive(Clone, Debug)]
pub struct ViewEntry {
    pub query: SelectStatement,
    /// Column names given in `CREATE VIEW v(a, b)`.
    pub aliases: Vec<roastedduck_common::ByteString>,
    /// The result types and names of the query, once bound.
    pub columns: crate::ViewColumns,
    /// `COMMENT ON COLUMN` values, by column name.
    pub column_comments:
        roastedduck_common::OrderedMap<roastedduck_common::ByteString, roastedduck_types::Value>,
    /// The `CREATE VIEW` statement as written (`ViewCatalogEntry::sql`); empty for views
    /// created without one, whose `ToSQL` is empty.
    pub sql: roastedduck_common::ByteString,
    /// How deeply `query` nests ([`ViewEntry::measured`]): binding a statement that reads
    /// the view copies, binds and drops it on a stack that fits it.
    pub depth: roastedduck_ast::StatementDepth,
    /// `CREATE SECURE VIEW`: an optimization barrier (DuckDB 2.0.1's
    /// `ViewCatalogEntry::security_type`).
    pub security_type: roastedduck_ast::ViewSecurityType,
}

impl ViewEntry {
    /// The definition of view `name` (`ViewCatalogEntry::GetInfo`).
    pub fn create_info(&self, name: roastedduck_common::ByteString) -> roastedduck_ast::CreateViewInfo {
        let columns = self.columns.get();
        roastedduck_ast::CreateViewInfo {
            view_name: name,
            aliases: self.aliases.clone(),
            types: columns.as_ref().map(|columns| columns.types.clone()).unwrap_or_default(),
            query: Box::new(self.query.clone()),
            names: columns.as_ref().map(|columns| columns.names.clone()).unwrap_or_default(),
            column_comments: self.column_comments.clone(),
            security_type: self.security_type,
            defer_binding: false,
        }
    }

    /// The view with the depth of its query measured.
    #[must_use]
    pub fn measured(mut self) -> Self {
        self.depth = roastedduck_ast::visit::query_depth(&mut self.query.node);
        self
    }
}

/// A user-defined type (DuckDB's `TypeCatalogEntry`): `CREATE TYPE name AS ...`.
#[derive(Clone, Debug)]
pub struct TypeEntry {
    /// The type the name stands for, fully bound.
    pub user_type: LogicalType,
}

/// A macro (DuckDB's `MacroCatalogEntry`, the base of `ScalarMacroCatalogEntry` and
/// `TableMacroCatalogEntry`): its overloads.
#[derive(Clone, Debug)]
pub struct MacroEntry {
    /// The overloads, in definition order; never empty.
    pub macros: Vec<MacroFunction>,
    /// How deeply the deepest body nests: expanding a call copies, walks, binds and drops
    /// the body on a stack that fits it.
    pub depth: roastedduck_ast::StatementDepth,
}

impl MacroEntry {
    /// The overloads `macros`, with the depth of their bodies measured.
    pub fn new(mut macros: Vec<MacroFunction>) -> Self {
        let depth = macros
            .iter_mut()
            .map(|function| match &mut function.kind {
                roastedduck_ast::MacroFunctionKind::Scalar(scalar) => {
                    roastedduck_ast::visit::expression_depth(&mut scalar.expression)
                }
                roastedduck_ast::MacroFunctionKind::Table(table) => {
                    roastedduck_ast::visit::query_depth(&mut table.query_node)
                }
            })
            .fold(
                roastedduck_ast::StatementDepth::default(),
                roastedduck_ast::StatementDepth::max,
            );
        Self { macros, depth }
    }
}

/// Type-specific contents of a catalog entry.
#[derive(Debug)]
pub enum EntryKind {
    Schema(SchemaEntry),
    ScalarFunction(ScalarFunctionSet),
    AggregateFunction(AggregateFunctionSet),
    /// A function that needs OVER (`WindowFunctionCatalogEntry`).
    WindowFunction(&'static crate::WindowFunction),
    TableFunction(TableFunctionSet),
    /// A COPY file format (`CopyFunctionCatalogEntry`).
    CopyFunction(Box<roastedduck_function::CopyFunction>),
    /// A pragma (`PragmaFunctionCatalogEntry`).
    PragmaFunction(roastedduck_function::PragmaFunctionSet),
    Table(TableEntry),
    View(ViewEntry),
    Index(IndexEntry),
    Sequence(SequenceEntry),
    /// `CREATE TYPE`.
    Type(TypeEntry),
    /// `CREATE MACRO ... AS expr` (`ScalarMacroCatalogEntry`).
    Macro(MacroEntry),
    /// `CREATE MACRO ... AS TABLE ...` (`TableMacroCatalogEntry`).
    TableMacro(MacroEntry),
    /// A collation an extension registers (`CollateCatalogEntry`).
    Collation(CollationEntry),
    /// `CREATE TRIGGER` (`TriggerCatalogEntry`): the trigger's definition, its name and
    /// schema in the entry and its set.
    Trigger(Box<roastedduck_ast::CreateTriggerInfo>),
}

impl EntryKind {
    /// Stamps the functions of a function entry with the entry's catalog and schema, as
    /// the constructors of DuckDB's function catalog entries do (`catalog_name` and
    /// `schema_name`, which serialized plans name the functions by).
    pub fn set_function_catalog(&mut self, catalog: impl AsRef<[u8]>, schema: &SchemaKey) {
        // A function names its schema by the schema's own name (a serialized plan's
        // `schema_name`).
        let (catalog, schema): (Arc<[u8]>, Arc<[u8]>) =
            (Arc::from(catalog.as_ref()), Arc::from(schema.leaf().as_bytes()));
        match self {
            Self::ScalarFunction(set) => {
                for function in &mut set.functions {
                    function.set_catalog_entry(&catalog, &schema);
                }
            }
            Self::AggregateFunction(set) => {
                for function in &mut set.functions {
                    function.set_catalog_entry(&catalog, &schema);
                }
            }
            Self::TableFunction(set) => {
                for function in &mut set.functions {
                    function.set_catalog_entry(&catalog, &schema);
                }
            }
            _ => {}
        }
    }
}

/// A collation (DuckDB's `CollateCatalogEntry`): the function computing the collated
/// value of a string.
#[derive(Clone, Debug)]
pub struct CollationEntry {
    pub function: roastedduck_function::ScalarFunction,
    /// Whether the collation can be combined with other collations.
    pub combinable: bool,
    /// Whether equality comparisons can skip the collation.
    pub not_required_for_equality: bool,
}

/// The next object id handed out (DuckDB's `DatabaseManager::NextOid`; ids below
/// `FIRST_OID` belong to built-in entries).
static NEXT_OID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(FIRST_OID);

/// The object IDs owned by one database instance (`DatabaseManager::next_oid`).
#[derive(Debug)]
pub struct OidAllocator(std::sync::atomic::AtomicU64);

impl Default for OidAllocator {
    fn default() -> Self {
        Self(std::sync::atomic::AtomicU64::new(FIRST_OID))
    }
}

impl OidAllocator {
    pub fn next_oid(&self) -> u64 {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }
}

/// The first object id of entries created after start-up.
const FIRST_OID: u64 = 20_000;

/// A fresh object id (`DatabaseManager::NextOid`).
pub fn next_oid() -> u64 {
    NEXT_OID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// A named object in the catalog.
#[derive(Debug)]
pub struct CatalogEntry {
    name: roastedduck_common::ByteString,
    /// The object id (`CatalogEntry::oid`).
    pub oid: u64,
    /// Built-in objects that users cannot drop.
    pub internal: bool,
    pub temporary: bool,
    /// The extension that registered the entry (empty without one).
    pub extension_name: roastedduck_common::ByteString,
    pub kind: EntryKind,
    /// The entries this one depends on (DuckDB's dependency manager subjects, see
    /// [`crate::dependencies::manager_dependencies`]); dropping one that a blocking
    /// dependency names requires CASCADE.
    pub dependencies: Vec<roastedduck_ast::LogicalDependency>,
    /// The dependencies the entry stores (DuckDB's `StandardEntry::dependencies`), which
    /// its `CreateInfo` carries into checkpoints and the WAL, in the iteration order of
    /// DuckDB's set. Mostly the same entries as `dependencies`, but an `ALTER` can change
    /// one and not the other, as in DuckDB.
    pub logical_dependencies: Vec<roastedduck_ast::LogicalDependency>,
    /// The table or sequence that owns this entry (`ALTER SEQUENCE ... OWNED BY`), which
    /// drops it along with itself. The link is part of the owned entry's version, as
    /// DuckDB keeps it in a dependency entry of its own: giving an entry an owner does
    /// not write a new version of the owner.
    pub owned_by: Option<roastedduck_ast::CatalogEntryInfo>,
    /// `COMMENT ON` (NULL without one).
    pub comment: roastedduck_types::Value,
    /// What a client or an extension notes on the entry (DuckDB's `CatalogEntry::tags`).
    pub tags: roastedduck_common::CaseInsensitiveMap<String>,
    /// How deeply the trees the entry stores nest ([`CatalogEntry::measure_trees`]):
    /// copying, serializing, rendering and dropping them recurse that deep.
    pub tree_depth: roastedduck_ast::StatementDepth,
}

impl CatalogEntry {
    pub fn new(name: impl Into<roastedduck_common::ByteString>, kind: EntryKind) -> Self {
        Self::with_oid(name, kind, next_oid())
    }

    /// An entry constructed by its owning catalog's allocator.
    pub fn with_oid(name: impl Into<roastedduck_common::ByteString>, kind: EntryKind, oid: u64) -> Self {
        Self {
            name: name.into(),
            oid,
            internal: false,
            temporary: false,
            extension_name: roastedduck_common::ByteString::new(),
            kind,
            dependencies: Vec::new(),
            logical_dependencies: Vec::new(),
            owned_by: None,
            comment: roastedduck_types::Value::default(),
            tags: roastedduck_common::CaseInsensitiveMap::default(),
            tree_depth: roastedduck_ast::StatementDepth::default(),
        }
    }

    /// The stack copying, serializing (WAL, checkpoint), rendering (`duckdb_views()`,
    /// `EXPORT DATABASE`) and dropping the entry's stored trees takes: the work that handles
    /// one entry runs on that much ([`roastedduck_common::stack::grow_to`]), whatever the
    /// statement or thread that does it.
    pub fn stack_size(&self) -> usize {
        self.tree_depth.stack_size()
    }

    /// Measures the trees the entry stores (`tree_depth`): a view's query, macro bodies, a
    /// table's defaults, generated columns, CHECKs and column types, an index's expressions,
    /// a type. A catalog set measures every entry it is given; the walk grows the stack
    /// itself.
    pub fn measure_trees(&mut self) {
        use roastedduck_ast::visit::{query_depth, trees_depth};
        self.tree_depth = match &mut self.kind {
            EntryKind::View(view) => {
                view.depth = query_depth(&mut view.query.node);
                let columns = view.columns.get();
                let types = columns.iter().flat_map(|columns| &columns.types);
                view.depth.max(trees_depth([], types))
            }
            EntryKind::Macro(function) | EntryKind::TableMacro(function) => function.depth,
            EntryKind::Table(table) => {
                let types: Vec<LogicalType> = table
                    .columns
                    .iter()
                    .map(|column| column.logical_type.clone())
                    .collect();
                let mut expressions: Vec<&mut ParsedExpression> = Vec::new();
                for column in &mut table.columns {
                    expressions.extend(column.default_value.as_mut());
                    expressions.extend(column.generated.as_mut());
                }
                for constraint in &mut table.constraints {
                    if let roastedduck_ast::Constraint::Check(check) = constraint {
                        expressions.push(&mut *check.expression);
                    }
                }
                trees_depth(expressions, types.iter())
            }
            EntryKind::Index(index) => {
                let types = index.info.scan_types.clone();
                trees_depth(index.info.parsed_expressions.iter_mut(), types.iter())
            }
            EntryKind::Type(ty) => trees_depth([], [&ty.user_type]),
            EntryKind::Trigger(trigger) => trigger
                .trigger_action
                .as_deref_mut()
                .map(query_depth)
                .unwrap_or_default(),
            _ => roastedduck_ast::StatementDepth::default(),
        };
    }

    /// A copy of this entry under the same name (`CatalogEntry::Copy`), for alters that
    /// only change metadata; `None` for entries that cannot be copied.
    pub fn try_copy(&self) -> Option<Self> {
        self.try_copy_with_oid(next_oid())
    }

    pub fn try_copy_with_oid(&self, oid: u64) -> Option<Self> {
        // The copy recurses along the stored trees.
        roastedduck_common::stack::grow_to(self.stack_size(), || self.copy_here(oid))
    }

    fn copy_here(&self, oid: u64) -> Option<Self> {
        let kind = match &self.kind {
            EntryKind::Table(table) => EntryKind::Table(table.clone()),
            EntryKind::View(view) => EntryKind::View(view.clone()),
            EntryKind::Sequence(sequence) => EntryKind::Sequence(sequence.clone()),
            EntryKind::Type(ty) => EntryKind::Type(ty.clone()),
            EntryKind::Macro(function) => EntryKind::Macro(function.clone()),
            EntryKind::TableMacro(function) => EntryKind::TableMacro(function.clone()),
            EntryKind::Index(index) => EntryKind::Index(index.clone()),
            EntryKind::Trigger(trigger) => EntryKind::Trigger(trigger.clone()),
            _ => return None,
        };
        let mut copy = Self::with_oid(self.name.clone(), kind, oid);
        copy.inherit_links(self);
        copy.internal = self.internal;
        copy.tree_depth = self.tree_depth;
        Some(copy)
    }

    /// Carries the catalog links of `previous` (the version this one replaces) over:
    /// temporariness, dependencies, the owner, the comment and the tags.
    pub fn inherit_links(&mut self, previous: &Self) {
        self.temporary = previous.temporary;
        self.dependencies.clone_from(&previous.dependencies);
        self.logical_dependencies
            .clone_from(&previous.logical_dependencies);
        self.owned_by.clone_from(&previous.owned_by);
        self.comment.clone_from(&previous.comment);
        self.tags.clone_from(&previous.tags);
    }

    /// This entry of the schema with key `schema` as the subject of a dependency (for a
    /// schema: the key of the schema containing it).
    ///
    /// A trigger is named with its table (`GetLookupProperties`): it is only unique within
    /// it.
    pub fn info(&self, schema: &SchemaKey) -> roastedduck_ast::CatalogEntryInfo {
        roastedduck_ast::CatalogEntryInfo {
            catalog_type: self.dependency_type(),
            schema: schema.clone(),
            name: self.name.clone(),
            table: self.trigger_table().cloned().unwrap_or_default(),
        }
    }

    /// The table a trigger is defined on.
    pub fn trigger_table(&self) -> Option<&roastedduck_common::ByteString> {
        match &self.kind {
            EntryKind::Trigger(trigger) => match &trigger.base_table.kind {
                roastedduck_ast::TableRefKind::BaseTable(table) => Some(table.qualified_name.name()),
                _ => None,
            },
            _ => None,
        }
    }

    /// Whether `info` names this entry of `schema`.
    pub fn is_described_by(&self, schema: &SchemaKey, info: &roastedduck_ast::CatalogEntryInfo) -> bool {
        info.catalog_type == self.dependency_type()
            && info.schema.eq_ignore_ascii_case(schema)
            && info.name.eq_ignore_ascii_case(&self.name)
            && info
                .table
                .eq_ignore_ascii_case(self.trigger_table().map_or(&[][..], |table| table.as_bytes()))
    }

    pub fn name(&self) -> &roastedduck_common::ByteString {
        &self.name
    }

    pub fn catalog_type(&self) -> CatalogType {
        match self.kind {
            EntryKind::Schema(_) => CatalogType::Schema,
            EntryKind::ScalarFunction(_) => CatalogType::ScalarFunction,
            EntryKind::AggregateFunction(_) => CatalogType::AggregateFunction,
            EntryKind::WindowFunction(_) => CatalogType::WindowFunction,
            EntryKind::TableFunction(_) => CatalogType::TableFunction,
            EntryKind::CopyFunction(_) => CatalogType::CopyFunction,
            EntryKind::PragmaFunction(_) => CatalogType::PragmaFunction,
            EntryKind::Table(_) => CatalogType::Table,
            EntryKind::View(_) => CatalogType::View,
            EntryKind::Index(_) => CatalogType::Index,
            EntryKind::Sequence(_) => CatalogType::Sequence,
            EntryKind::Type(_) => CatalogType::Type,
            EntryKind::Macro(_) => CatalogType::Macro,
            EntryKind::TableMacro(_) => CatalogType::TableMacro,
            EntryKind::Collation(_) => CatalogType::Collation,
            EntryKind::Trigger(_) => CatalogType::Trigger,
        }
    }

    /// The type a dependency on this entry records (`CatalogEntryInfo::type`).
    pub fn dependency_type(&self) -> roastedduck_ast::CatalogType {
        self.catalog_type().to_ast()
    }

    pub fn as_schema(&self) -> Option<&SchemaEntry> {
        match &self.kind {
            EntryKind::Schema(schema) => Some(schema),
            _ => None,
        }
    }
}
