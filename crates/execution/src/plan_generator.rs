//! Conversion of resolved logical plans into physical plans (DuckDB's
//! `PhysicalPlanGenerator`). Logical operators without a ported physical counterpart
//! raise `Not implemented`.

use std::collections::HashMap;
use std::sync::Arc;

use crate::operators::{
    MergeIntoOperator, PhysicalMergeActionSource, PhysicalMergeInto, PhysicalPartitionedAggregate,
    PhysicalPerfectHashAggregate, SharedAppend,
};
use roastedduck_ast::MergeActionType;
use roastedduck_ast::{JoinType, OrderByNullType, OrderType};
use roastedduck_catalog::{Catalog, CatalogEntry, EntryKind, Transaction};
use roastedduck_common::{ByteString, Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_function::TablePartitionInfo;
use roastedduck_functions::aggregate::distributive::first_last_any::first_function;
use roastedduck_functions::aggregate::sorted::{
    self, NullOrder, OrderModifiers, OrderType as SortOrderType, SortedOrder,
};
use roastedduck_planner::expression::{
    AggregateType, BoundAggregateExpression, BoundConjunctionExpression, BoundOrderByNode, BoundOrderModifier,
};
use roastedduck_planner::operator::{
    COLUMN_IDENTIFIER_ROW_ID, GroupingSet, JoinCondition, LogicalAggregate, LogicalComparisonJoin,
    LogicalDelete, LogicalGet, LogicalInsert, LogicalMergeInto, LogicalUpdate,
};
use roastedduck_planner::{
    BoundLimitNode, Expression, ExpressionKind, ExpressionType, LogicalKind, LogicalOperator,
    LogicalOperatorType,
};
use roastedduck_storage::{DataTable, StorageIndex, TableConstraints};
use roastedduck_types::{ColumnIndex, DataChunk, LogicalType, LogicalTypeId, PhysicalType, Value};

use crate::constraints::table_constraints;
mod asof_join;
mod comparison_join;
pub(crate) mod explain;
pub mod order_preservation;
mod window;

pub use comparison_join::JoinPlanSettings;
pub use explain::ExplainOutput;

use crate::expression_executor::ExpressionExecutor;
use crate::operator::{PhysicalOperator, PhysicalRef, SinkData};
use crate::operators::{
    AlterEntryAction, CatalogTableCreator, CreateIndexAction, CreateSchemaAction, CreateSequenceAction,
    CreateViewAction, DdlAction, DropAction, InsertTarget, PhysicalBatchInsert, PhysicalCreateTable,
    PhysicalDdl, PhysicalDelete, PhysicalInsert, PhysicalSeqScan, PhysicalUpdate, ScanExplainInfo,
};
use crate::operators::{
    BATCH_LIMIT_THRESHOLD, PhysicalColumnDataScan, PhysicalDummyScan, PhysicalFilter, PhysicalHashAggregate,
    PhysicalLimit, PhysicalLimitPercent, PhysicalOrder, PhysicalProjection, PhysicalStreamingLimit,
    PhysicalTableScan, PhysicalTopN, PhysicalUngroupedAggregate, RemoteModifyTarget,
};
use crate::operators::{CreateEntryAction, PhysicalCreateType, PhysicalCrossProduct, bind_table_indexes};
use crate::operators::{CteData, PhysicalCte, PhysicalCteScan, PhysicalRecursiveCte};
use crate::operators::{
    DelimShared, PhysicalBlockwiseNLJoin, PhysicalDelimJoin, PhysicalDelimScan, PhysicalHashJoin,
    PhysicalUnion,
};
use crate::operators::{
    PhysicalExpressionScan, PhysicalPivot, PhysicalReservoirSample, PhysicalStreamingSample, PhysicalUnnest,
};
use roastedduck_optimizer::rule::{RuleOutcome, apply_ordered_aggregate};

/// Resolve aggregate state-size callbacks at physical preparation, after optimization
/// has removed unused expressions. This also serves prepared statements, which bind
/// again when executed and do not allocate aggregate states during preparation.
pub fn verify_aggregate_state_layouts(plan: &mut LogicalOperator) -> Result<()> {
    fn expression(expr: &mut Expression) -> Result<()> {
        expr.try_for_each_child_mut(expression)?;
        if let ExpressionKind::Aggregate(aggregate) = &expr.kind {
            aggregate.function.ops.verify_state_layout()?;
        }
        Ok(())
    }
    for child in &mut plan.children {
        verify_aggregate_state_layouts(child)?;
    }
    plan.try_for_each_expression_mut(expression)
}

/// Fails as physical planning does if a `VALUES` row cannot be evaluated: rows of constant
/// expressions are evaluated once planned, so a statement with such a row cannot be prepared
/// (`CreatePlan(LogicalExpressionGet &)`). The optimizer folded what evaluates.
pub fn verify_constant_rows(plan: &LogicalOperator) -> Result<()> {
    if let LogicalKind::ExpressionGet {
        expressions: rows, ..
    } = &plan.kind
        && plan
            .children
            .first()
            .is_some_and(|child| matches!(child.kind, LogicalKind::DummyScan { .. }))
        && rows.iter().flatten().all(Expression::is_foldable)
    {
        for expression in rows.iter().flatten() {
            if !matches!(expression.kind, ExpressionKind::Constant(_)) {
                ExpressionExecutor::evaluate_scalar(expression)?;
            }
        }
    }
    plan.children.iter().try_for_each(verify_constant_rows)
}

/// Converts a logical plan whose column references are resolved into a physical plan.
/// Plans that read or change tables or the catalog need [`create_physical_plan_with`].
pub fn create_physical_plan(mut op: LogicalOperator) -> Result<PhysicalRef> {
    verify_aggregate_state_layouts(&mut op)?;
    op.estimate_cardinality();
    PlanGenerator::default().plan(op)
}

/// Converts a logical plan into a physical plan running in `context`'s transaction
/// (DuckDB's `PhysicalPlanGenerator::PlanInternal`).
pub fn create_physical_plan_with(mut op: LogicalOperator, context: &PlanContext) -> Result<PhysicalPlan> {
    verify_aggregate_state_layouts(&mut op)?;
    let estimate = op.estimate_cardinality();
    op.estimated_cardinality = Some(estimate);
    let mut generator = PlanGenerator {
        context: Some(context.clone()),
        ..PlanGenerator::default()
    };
    let mut root = generator.plan(op)?;
    if context.debug_verify_vector.verifies_operators() {
        let estimate = generator
            .estimates
            .get(&explain::operator_key(root.as_ref()))
            .copied();
        root = Arc::new(crate::operators::PhysicalVerifyVector::new(
            root,
            context.debug_verify_vector,
        ));
        if let Some(estimate) = estimate {
            generator
                .estimates
                .insert(explain::operator_key(root.as_ref()), estimate);
        }
    }
    Ok(PhysicalPlan {
        root,
        estimates: CardinalityEstimates(Arc::new(std::mem::take(&mut generator.estimates))),
        delim_joins: DelimJoins(std::mem::take(&mut generator.delim_explain)),
    })
}

/// A physical plan with what the planner knows about its operators.
#[derive(Debug)]
pub struct PhysicalPlan {
    pub root: PhysicalRef,
    pub estimates: CardinalityEstimates,
    pub delim_joins: DelimJoins,
}

/// How the delim joins of a plan are shown, by join.
#[derive(Debug, Default)]
pub struct DelimJoins(HashMap<usize, explain::DelimExplain>);

impl DelimJoins {
    /// How `op` is shown if it is the join of a delim join.
    pub(crate) fn get(&self, op: &dyn PhysicalOperator) -> Option<&explain::DelimExplain> {
        self.0.get(&explain::operator_key(op))
    }
}

/// The estimated cardinality of the operators of a physical plan (DuckDB keeps it in
/// `PhysicalOperator::estimated_cardinality`).
#[derive(Clone, Debug, Default)]
pub struct CardinalityEstimates(Arc<HashMap<usize, u64>>);

#[cfg(test)]
impl FromIterator<(usize, u64)> for CardinalityEstimates {
    fn from_iter<I: IntoIterator<Item = (usize, u64)>>(estimates: I) -> Self {
        Self(Arc::new(estimates.into_iter().collect()))
    }
}

impl CardinalityEstimates {
    /// The estimate for `op`, 0 if it has none.
    pub fn get(&self, op: &PhysicalRef) -> u64 {
        self.get_by_key(explain::operator_key(op.as_ref()))
    }

    /// The estimate for the operator at address `key` (`operator_key`), 0 if it has none.
    pub fn get_by_key(&self, key: usize) -> u64 {
        self.0.get(&key).copied().unwrap_or(0)
    }
}

/// What planning statements on tables and the catalog needs (DuckDB's `ClientContext`
/// as seen by the physical planner).
#[derive(Clone, Debug)]
pub struct PlanContext {
    /// The transaction the statement runs in.
    pub transaction: Arc<Transaction>,
    /// The attached catalogs, the default one first.
    pub catalogs: Vec<Arc<Catalog>>,
    /// The settings that steer join planning.
    pub join_settings: JoinPlanSettings,
    /// Which plans `EXPLAIN` shows.
    pub explain_output: ExplainOutput,
    /// The statement's text, shown by `EXPLAIN ANALYZE`.
    pub query: ByteString,
    /// The client for the rewrites DuckDB's planner makes when the optimizer is enabled
    /// (the ordered aggregates of DISTINCT ON); `None` with the optimizer disabled.
    pub optimizer_client: Option<Arc<roastedduck_planner::ClientContext>>,
    /// The `threads` setting: whether inserts run in parallel and `UseBatchIndex`.
    pub threads: usize,
    /// The `preserve_insertion_order` setting.
    pub preserve_insertion_order: bool,
    /// The `index_scan_max_count` and `index_scan_percentage` settings.
    pub index_scan: (u64, f64),
    /// The client, for the collations planning pushes (`ExpressionBinder::PushCollation`).
    pub client: Arc<roastedduck_planner::ClientContext>,
    /// `debug_verify_vector`: its operator modes put a [`PhysicalVerifyVector`] on top of
    /// the plan.
    pub debug_verify_vector: crate::operators::DebugVectorVerification,
}

impl PlanContext {
    /// The catalog called `name`; `""` is the default catalog.
    fn catalog(&self, name: impl AsRef<[u8]>) -> Result<Arc<Catalog>> {
        let name = name.as_ref();
        let found = if name.is_empty() {
            self.catalogs.first()
        } else {
            self.catalogs
                .iter()
                .find(|catalog| catalog.name().eq_ignore_ascii_case(name))
        };
        found.cloned().ok_or_else(|| {
            Error::catalog(roastedduck_common::byte_format!(
                "Catalog with name {name} does not exist!"
            ))
        })
    }
}

/// Lets a function that cannot leave out columns scan all of them in order, as it does
/// anyway, and returns the columns the plan reads if they differ from that.
fn scan_all_columns(get: &mut LogicalGet) -> Option<Vec<Expression>> {
    let count = get.returned_types.len();
    if get.function.projection_pushdown || get.function.projected_output || !get.projection_ids.is_empty() {
        return None;
    }
    // Such a scan does not take the filters of joins above it.
    get.dynamic_filters = None;
    // Virtual columns are not among those of the function.
    let columns: Vec<usize> = get
        .column_ids
        .iter()
        .map(|column| usize::try_from(column.index).ok().filter(|&index| index < count))
        .collect::<Option<_>>()?;
    if columns.iter().copied().eq(0..count) {
        return None;
    }
    let filters = std::mem::take(&mut get.table_filters.filters);
    get.table_filters.filters = filters
        .into_iter()
        .map(|(position, filter)| (columns[position], filter))
        .collect();
    get.column_ids = (0..count as u64).map(ColumnIndex::new).collect();
    Some(
        columns
            .into_iter()
            .map(|column| Expression::reference("", get.returned_types[column].clone(), column as u64))
            .collect(),
    )
}

/// The scan's filters with their expressions ready to run (DuckDB's `CreateTableFilterSet`).
fn table_filter_set(
    get: &LogicalGet,
    context: Option<&PlanContext>,
) -> Option<roastedduck_storage::TableFilterSet> {
    let filter_set = &get.table_filters;
    if filter_set.is_empty() {
        return None;
    }
    let mut filters = roastedduck_storage::TableFilterSet::default();
    filters
        .row_group_filters
        .clone_from(&filter_set.row_group_filters);
    let settings = context
        .map(|ctx| roastedduck_optimizer::statistics_propagator::DivisionSettings::from_client(&ctx.client))
        .unwrap_or_default();
    for (&position, filter) in &filter_set.filters {
        filters.filters.insert(
            position,
            crate::operators::bind_scan_filters(filter.clone(), settings),
        );
    }
    Some(filters)
}

/// What `EXPLAIN` lists under `Projections` for each scanned column of `get` (the names
/// DuckDB's `PhysicalTableScan::ParamsToString` builds with `AddProjectionNames`).
fn projection_names(get: &LogicalGet) -> Result<Vec<ByteString>> {
    get.column_ids
        .iter()
        .map(|column| {
            let (Some(name), Some(ty)) = (
                get.names.get(column.index as usize),
                get.returned_types.get(column.index as usize),
            ) else {
                return Ok(get.column_name(column));
            };
            let mut result = ByteString::new();
            add_projection_names(column, name, ty, &mut result)?;
            Ok(result)
        })
        .collect()
}

/// The name of a scanned column, or of each of its fields read, one per line (DuckDB's
/// `AddProjectionNames`).
fn add_projection_names(
    index: &ColumnIndex,
    name: &[u8],
    ty: &LogicalType,
    result: &mut ByteString,
) -> Result<()> {
    if index.child_indexes.is_empty() {
        // No fields projected out.
        if !result.is_empty() {
            result.push(b'\n');
        }
        result.push_bytes(name);
        return Ok(());
    }
    let variant_field = |child: &ColumnIndex, result: &mut ByteString| {
        let field_type = if child.has_type() {
            child.ty.clone()
        } else {
            LogicalType::variant()
        };
        add_projection_names(
            child,
            &roastedduck_common::byte_format!("{name}.{}", child.field_name()),
            &field_type,
            result,
        )
    };
    match ty.id() {
        LogicalTypeId::Struct | LogicalTypeId::Tuple => {
            let fields = ty.struct_children().unwrap_or_default();
            for child in &index.child_indexes {
                if child.has_primary_index() {
                    let (field, field_type) = fields
                        .get(child.index as usize)
                        .ok_or_else(|| Error::internal("projected struct field out of range"))?;
                    add_projection_names(
                        child,
                        &roastedduck_common::byte_format!("{name}.{field}"),
                        field_type,
                        result,
                    )?;
                } else {
                    variant_field(child, result)?;
                }
            }
            Ok(())
        }
        LogicalTypeId::Variant => {
            for child in &index.child_indexes {
                variant_field(child, result)?;
            }
            Ok(())
        }
        _ => Err(Error::internal(roastedduck_common::byte_format!(
            "Unexpected type ({ty}) in AddProjectionNames"
        ))),
    }
}

/// The storage of a table entry (`DuckTableEntry::GetStorage`).
fn table_storage(entry: &CatalogEntry) -> Result<Arc<DataTable>> {
    match &entry.kind {
        EntryKind::Table(table) => table.storage.clone().ok_or_else(|| {
            Error::internal(roastedduck_common::byte_format!(
                "table {} has no storage",
                entry.name()
            ))
        }),
        _ => Err(Error::internal(roastedduck_common::byte_format!(
            "{} is not a table",
            entry.name()
        ))),
    }
}

/// State carried through physical planning (DuckDB's `PhysicalPlanGenerator`).
#[derive(Debug, Default)]
struct PlanGenerator {
    recursive_changes: std::collections::HashSet<usize>,
    /// The delim joins being planned, innermost last; their delim gets read the data of
    /// the innermost one.
    delim: Vec<(Arc<DelimShared>, usize)>,
    /// The delim scans of each delim join being planned (DuckDB's `GatherDelimScans`).
    delim_scans: Vec<Vec<Arc<PhysicalDelimScan>>>,
    /// The number of the last planned delim join (DuckDB's `delim_index`).
    delim_index: u64,
    /// How `EXPLAIN` shows the delim joins, by the address of their join.
    delim_explain: HashMap<usize, explain::DelimExplain>,
    /// Materialised CTEs by table index (`materialized_ctes`), with the recursion depth
    /// they were planned at.
    materialized: HashMap<u64, (Arc<CteData>, usize)>,
    /// Recursive CTE working tables and their types by table index
    /// (`recursive_cte_tables`).
    working_tables: HashMap<u64, (Arc<CteData>, Vec<LogicalType>)>,
    /// The recurring tables of recursive CTEs (`recurring.<name>`), by table index.
    recurring_tables: HashMap<u64, (Arc<CteData>, Vec<LogicalType>)>,
    /// Per recursive CTE being planned (outermost first), the data from outside it that
    /// its parts read.
    external: Vec<Vec<Arc<dyn SinkData>>>,
    /// The transaction and catalogs for plans on tables.
    context: Option<PlanContext>,
    /// The estimated cardinality of each planned operator, by operator address (DuckDB
    /// keeps it in `PhysicalOperator::estimated_cardinality`), for `EXPLAIN`.
    estimates: HashMap<usize, u64>,
}

impl PlanGenerator {
    /// Records that a scan at the current depth reads `data` produced at `depth`: every
    /// recursive CTE in between must wait for it. Returns whether the scan is external.
    fn read_from(&mut self, data: &Arc<dyn SinkData>, depth: usize) -> bool {
        let Some(levels) = self.external.get_mut(depth..) else {
            return false;
        };
        for level in levels.iter_mut() {
            level.push(Arc::clone(data));
        }
        !levels.is_empty()
    }

    /// The join planning settings of the client (defaults without a plan context).
    fn join_settings(&self) -> JoinPlanSettings {
        self.context
            .as_ref()
            .map_or_else(JoinPlanSettings::default, |context| context.join_settings)
    }

    /// `CreatePlan(LogicalLimit &)` without a percentage: a parallel streaming limit when
    /// the order does not matter, a batch limit when it does and the sources number their
    /// batches, a single-threaded streaming limit otherwise.
    fn plan_limit(
        &self,
        types: Vec<LogicalType>,
        limit: BoundLimitNode,
        offset: BoundLimitNode,
        child: PhysicalRef,
    ) -> Result<PhysicalRef> {
        let (threads, preserve_setting) = self.context.as_ref().map_or((1, true), |context| {
            (context.threads, context.preserve_insertion_order)
        });
        if !matches!(offset, BoundLimitNode::Unset)
            && let Some(context) = &self.context
            && !order_preservation::preserve_insertion_order(child.as_ref(), preserve_setting)
        {
            context.client.log_warning(
                "OFFSET is applied to a query whose row order is not guaranteed - the result may differ between \
                 runs. This happens when the query contains order-breaking operators (e.g. hash joins or \
                 aggregations), reads from a source that does not preserve order, or when \
                 preserve_insertion_order=false. Add an ORDER BY to make the result deterministic.",
            )?;
        }
        // Keep the LIMIT node to apply OFFSET and trim the last chunk.
        let child = limited_distinct(&child, &limit, &offset).unwrap_or(child);
        if !order_preservation::preserve_insertion_order(child.as_ref(), preserve_setting) {
            return Ok(Arc::new(PhysicalStreamingLimit::new(
                types, limit, offset, true, child,
            )));
        }
        if order_preservation::use_batch_index(child.as_ref(), threads)
            && use_batch_limit(child.as_ref(), &limit, &offset)
        {
            return Ok(Arc::new(PhysicalLimit::new(types, limit, offset, child)));
        }
        Ok(Arc::new(PhysicalStreamingLimit::new(
            types, limit, offset, false, child,
        )))
    }

    fn context(&self) -> Result<&PlanContext> {
        self.context
            .as_ref()
            .ok_or_else(|| Error::internal("planning a statement on tables requires a plan context"))
    }

    /// A base table scan (DuckDB's `CreatePlan(LogicalGet&)` with `TableScanFunction`):
    /// logical column indexes become physical storage indexes.
    fn plan_table_scan(
        &self,
        get: &LogicalGet,
        entry: &CatalogEntry,
        mut types: Vec<LogicalType>,
    ) -> Result<PhysicalRef> {
        let context = self.context()?;
        let storage = table_storage(entry)?;
        let EntryKind::Table(table) = &entry.kind else {
            return Err(Error::internal("table scan of a non-table"));
        };
        let mut column_ids = get
            .column_ids
            .iter()
            .map(|column| {
                if column.index == COLUMN_IDENTIFIER_ROW_ID {
                    return Ok(StorageIndex::row_id());
                }
                if column.index == roastedduck_storage::COLUMN_IDENTIFIER_ROW_NUMBER {
                    return Ok(StorageIndex::new(column.index));
                }
                let physical = usize::try_from(column.index)
                    .ok()
                    .and_then(|logical| table.logical_to_physical(logical))
                    .ok_or_else(|| Error::internal("scan of a generated column"))?;
                Ok(StorageIndex::from_column_index(column, physical as u64))
            })
            .collect::<Result<Vec<_>>>()?;
        if column_ids.is_empty() {
            // Nothing is read (e.g. `count(*)`): scan the row ids for the cardinality.
            column_ids.push(StorageIndex::row_id());
            types = vec![LogicalType::BIGINT];
        }
        let projection = get.projection_ids.iter().map(|&id| id as usize).collect();
        let filters = table_filter_set(get, Some(context));
        // `TableScanInitGlobal` binds the ART indexes before it tries an index scan, which
        // it only does for a single filter.
        if filters.as_ref().is_some_and(|filters| filters.filters.len() == 1) {
            storage.indexes().mark_bound();
        }
        if (filters.is_some() || get.dynamic_filters.is_some())
            && let Some(table_entry) = &get.table
        {
            crate::operators::bind_table_indexes_with_intent(
                &context.client,
                table_entry,
                crate::operators::IndexBindIntent::Read("ART"),
            )?;
        }
        let explain = ScanExplainInfo {
            table: get
                .table_schema
                .as_ref()
                .map(|(catalog, schema)| roastedduck_ast::qualifier_to_string(catalog, schema, entry.name()))
                .unwrap_or_default(),
            column_names: get
                .column_ids
                .iter()
                .map(|column| {
                    if column.is_row_id_column() {
                        ByteString::from("rowid")
                    } else {
                        column.name(get.column_name(column))
                    }
                })
                .collect(),
            projection_names: projection_names(get)?,
            virtual_columns: get
                .column_ids
                .iter()
                .enumerate()
                .filter(|(_, column)| {
                    column.is_row_id_column()
                        || column.index == roastedduck_storage::COLUMN_IDENTIFIER_ROW_NUMBER
                })
                .map(|(position, _)| position)
                .collect(),
            sample_method: get
                .sample_options
                .as_ref()
                .map(|sample| sample.system_scan_description()),
            file_filters: get.file_filters.explain_params(),
        };
        let mut scan = PhysicalSeqScan::new(
            types,
            storage,
            Arc::clone(&context.transaction),
            column_ids,
            filters,
            projection,
        )
        .with_dynamic_filters(get.dynamic_filters.clone())
        .with_index_scan(Some(context.index_scan))
        .with_explain_info(explain)
        .with_row_group_order(get.row_group_order.clone())
        .with_casts(Arc::clone(&context.client.casts));
        if let Some(sample) = &get.sample_options {
            scan = if sample.is_percentage {
                let percentage = sample.sample_size.as_f64().unwrap_or(100.0);
                scan.with_sampling(percentage / 100.0, sample.seed)
            } else {
                scan.with_row_sampling(sample.sample_rate, sample.seed)
            };
        }
        Ok(Arc::new(scan))
    }

    /// `INSERT` (DuckDB's `CreatePlan(LogicalInsert&)`); the defaults of columns missing
    /// from the input are computed by a projection (`PhysicalInsert::ResolveDefaults`).
    fn plan_insert(&self, insert: &LogicalInsert, child: PhysicalRef, buffered: bool) -> Result<PhysicalRef> {
        let context = self.context()?;
        if let EntryKind::Table(table) = &insert.table.kind
            && let Some(backend) = &table.backend
        {
            backend.validate_insert(insert.return_chunk)?;
            if let Some(plan) = backend.insert_plan() {
                return remote_insert(context, plan, resolve_defaults(insert, child)?);
            }
            let rows = resolve_defaults(insert, child)?;
            let rows = cast_to_stored_types(context, &*context.catalog(&insert.catalog)?, rows)?;
            return remote_modify(context, rows, &insert.table, RemoteModifyTarget::Insert, buffered);
        }
        // `BindIndexes` of the operator's initialization.
        bind_table_indexes(&context.client, &insert.table)?;
        let storage = table_storage(&insert.table)?;
        let child = resolve_defaults(insert, child)?;
        let constraints = table_constraints(
            &context.transaction,
            &context.catalogs,
            &insert.table,
            &storage,
            &insert.bound_constraints,
        )?;
        let parallel_ok = !insert.return_chunk && !refers_to_itself(&constraints, &storage);
        Ok(insert_operator(
            context,
            child,
            InsertTarget::Table(storage),
            constraints,
            insert.return_chunk,
            parallel_ok,
        ))
    }

    /// `DELETE`: the first expression references the row id column of the input, the others
    /// the columns to return.
    fn plan_delete(
        &self,
        delete: &LogicalDelete,
        expressions: &[Expression],
        child: PhysicalRef,
        buffered: bool,
    ) -> Result<PhysicalRef> {
        let context = self.context()?;
        if let EntryKind::Table(table) = &delete.table.kind
            && let Some(backend) = &table.backend
        {
            backend.validate_delete(delete.return_chunk)?;
            let row_id = match expressions.first().map(|e| &e.kind) {
                Some(ExpressionKind::Reference(r)) => r.index as usize,
                _ => return Err(Error::internal("DELETE without row identity")),
            };
            let target = RemoteModifyTarget::Delete(row_id);
            return remote_modify(context, child, &delete.table, target, buffered);
        }
        // `BindIndexes` of the operator's initialization.
        bind_table_indexes(&context.client, &delete.table)?;
        let storage = table_storage(&delete.table)?;
        let row_id_index = match expressions.first().map(|expression| &expression.kind) {
            Some(ExpressionKind::Reference(reference)) => reference.index as usize,
            _ => return Err(Error::internal("DELETE without a row id reference")),
        };
        let return_columns = delete
            .return_columns
            .iter()
            .map(
                |&column| match expressions.get(column as usize).map(|e| &e.kind) {
                    Some(ExpressionKind::Reference(reference)) => Ok(reference.index),
                    _ => Err(Error::internal("DELETE without a reference to a returned column")),
                },
            )
            .collect::<Result<Vec<_>>>()?;
        let constraints = table_constraints(
            &context.transaction,
            &context.catalogs,
            &delete.table,
            &storage,
            &delete.bound_constraints,
        )?;
        Ok(Arc::new(
            PhysicalDelete::new(
                child,
                storage,
                Arc::clone(&context.transaction),
                row_id_index,
                delete.return_chunk,
            )
            .with_return_columns(&return_columns)?
            .returning_row_id()
            .with_constraints(constraints),
        ))
    }

    /// `UPDATE`: a projection computes the new values (`DEFAULT` becomes the column's
    /// default) followed by the row id, the input's last column.
    fn plan_update(
        &self,
        update: LogicalUpdate,
        expressions: Vec<Expression>,
        child: PhysicalRef,
        buffered: bool,
    ) -> Result<PhysicalRef> {
        let context = self.context()?;
        if let EntryKind::Table(table) = &update.table.kind
            && let Some(backend) = &table.backend
        {
            let defaults: Vec<bool> = expressions
                .iter()
                .map(|e| matches!(e.kind, ExpressionKind::Default))
                .collect();
            backend.validate_update(update.return_chunk, defaults.contains(&true))?;
            let row_id = child
                .types()
                .len()
                .checked_sub(1)
                .ok_or_else(|| Error::internal("UPDATE without row identity"))?;
            let mut projections = expressions
                .into_iter()
                .map(|e| {
                    if matches!(e.kind, ExpressionKind::Default) {
                        Expression::constant(Value::null(e.return_type))
                    } else {
                        e
                    }
                })
                .collect::<Vec<_>>();
            projections.push(Expression::reference("", LogicalType::BIGINT, row_id as u64));
            let types = projections.iter().map(|e| e.return_type.clone()).collect();
            let child: PhysicalRef = Arc::new(PhysicalProjection::new(types, projections, child));
            let child = cast_to_stored_types(context, &*context.catalog(&update.catalog)?, child)?;
            let target = RemoteModifyTarget::Update(update.columns, defaults);
            return remote_modify(context, child, &update.table, target, buffered);
        }
        // `BindIndexes` of the operator's initialization.
        bind_table_indexes(&context.client, &update.table)?;
        let storage = table_storage(&update.table)?;
        let row_id = child
            .types()
            .len()
            .checked_sub(1)
            .ok_or_else(|| Error::internal("UPDATE input without a row id"))?;
        let mut projections = Vec::with_capacity(expressions.len() + 1);
        for (expression, &column) in expressions.into_iter().zip(&update.columns) {
            if matches!(expression.kind, ExpressionKind::Default) {
                let default = update
                    .bound_defaults
                    .get(column)
                    .cloned()
                    .ok_or_else(|| Error::internal("update without a default"))?;
                projections.push(default);
            } else {
                projections.push(expression);
            }
        }
        projections.push(Expression::reference("", LogicalType::BIGINT, row_id as u64));
        let types = projections.iter().map(|e| e.return_type.clone()).collect();
        let child: PhysicalRef = Arc::new(PhysicalProjection::new(types, projections, child));
        let constraints = table_constraints(
            &context.transaction,
            &context.catalogs,
            &update.table,
            &storage,
            &update.bound_constraints,
        )?;
        let operator = PhysicalUpdate::new(
            child,
            storage,
            Arc::clone(&context.transaction),
            update.columns,
            constraints,
            update.update_is_del_and_insert,
            update.return_chunk,
        );
        Ok(Arc::new(if update.capture_old_rows {
            operator.with_old_rows()
        } else {
            operator
        }))
    }

    /// `MERGE INTO` (DuckDB's `DuckCatalog::PlanMergeInto` and `PlanMergeIntoAction`):
    /// each action gets its own INSERT, UPDATE or DELETE operator, fed by the merge; the
    /// operators that append share one append.
    fn plan_merge_into(
        &mut self,
        merge: LogicalMergeInto,
        child: PhysicalRef,
        buffered: bool,
    ) -> Result<PhysicalRef> {
        let context = self.context()?;
        if let EntryKind::Table(table) = &merge.table.kind
            && let Some(backend) = &table.backend
        {
            let backend = backend.clone();
            return self.plan_remote_merge(merge, child, &backend, buffered);
        }
        // `BindIndexes` of the operator's initialization.
        bind_table_indexes(&context.client, &merge.table)?;
        let storage = table_storage(&merge.table)?;
        let table_types = storage.types();
        let constraints = table_constraints(
            &context.transaction,
            &context.catalogs,
            &merge.table,
            &storage,
            &merge.bound_constraints,
        )?;
        let append = SharedAppend::default();
        // Threads append in parallel unless several actions append to the table, or its rows may
        // refer to each other (see `insert_operator`).
        let appending_actions = merge
            .actions
            .iter()
            .flat_map(|(_, actions)| actions)
            .filter(|action| match action.action_type {
                MergeActionType::MergeInsert => true,
                MergeActionType::MergeUpdate => action.update_is_del_and_insert,
                _ => false,
            })
            .count();
        let parallel_insert = appending_actions == 1
            && !merge.return_chunk
            && context.threads > 1
            && !refers_to_itself(&constraints, &storage);
        let input_types = child.types().to_vec();
        let row_id = Expression::reference("", LogicalType::BIGINT, merge.row_id_start as u64);
        let mut actions = Vec::with_capacity(merge.actions.len());
        for (condition, bound_actions) in merge.actions {
            let mut planned = Vec::with_capacity(bound_actions.len());
            for action in bound_actions {
                let action_type = action.action_type;
                let source = |types: Vec<LogicalType>| -> PhysicalRef {
                    Arc::new(PhysicalMergeActionSource::new(types, condition, action_type))
                };
                let mut operator = MergeIntoOperator {
                    action_type: action.action_type,
                    condition: action.condition,
                    op: None,
                    expressions: Vec::new(),
                };
                match action.action_type {
                    MergeActionType::MergeUpdate => {
                        // The new values followed by the row id (`PhysicalUpdate`'s input).
                        for (expression, &column) in action.expressions.into_iter().zip(&action.columns) {
                            if matches!(expression.kind, ExpressionKind::Default) {
                                operator.expressions.push(
                                    merge
                                        .bound_defaults
                                        .get(column)
                                        .cloned()
                                        .ok_or_else(|| Error::internal("update without a default"))?,
                                );
                            } else {
                                operator.expressions.push(expression);
                            }
                        }
                        operator.expressions.push(row_id.clone());
                        let types = operator
                            .expressions
                            .iter()
                            .map(|e| e.return_type.clone())
                            .collect();
                        operator.op = Some(Arc::new(
                            PhysicalUpdate::new(
                                source(types),
                                Arc::clone(&storage),
                                Arc::clone(&context.transaction),
                                action.columns,
                                constraints.clone(),
                                action.update_is_del_and_insert,
                                merge.return_chunk,
                            )
                            .with_shared_append(Arc::clone(&append)),
                        ));
                    }
                    MergeActionType::MergeDelete => {
                        operator.op = Some(Arc::new(
                            PhysicalDelete::new(
                                source(input_types.clone()),
                                Arc::clone(&storage),
                                Arc::clone(&context.transaction),
                                merge.row_id_start,
                                merge.return_chunk,
                            )
                            .with_return_columns(&merge.delete_return_columns)?
                            .with_constraints(constraints.clone()),
                        ));
                    }
                    MergeActionType::MergeInsert => {
                        let mut expressions = action.expressions;
                        if !action.column_index_map.is_empty() {
                            let mut mapped = Vec::with_capacity(action.column_index_map.len());
                            for (column, source) in action.column_index_map.iter().enumerate() {
                                mapped.push(match source {
                                    Some(source) => expressions
                                        .get(*source)
                                        .cloned()
                                        .ok_or_else(|| Error::internal("insert column map out of range"))?,
                                    None => merge
                                        .bound_defaults
                                        .get(column)
                                        .cloned()
                                        .ok_or_else(|| Error::internal("insert without a default"))?,
                                });
                            }
                            expressions = mapped;
                        }
                        let input = Arc::new(PhysicalProjection::new(
                            table_types.clone(),
                            expressions.clone(),
                            source(input_types.clone()),
                        ));
                        operator.expressions = expressions;
                        let insert = PhysicalInsert::new(
                            input,
                            InsertTarget::Table(Arc::clone(&storage)),
                            Arc::clone(&context.transaction),
                            constraints.clone(),
                            merge.return_chunk,
                        );
                        operator.op = Some(Arc::new(if parallel_insert {
                            insert.with_parallel(true)
                        } else {
                            insert.with_shared_append(Arc::clone(&append))
                        }));
                    }
                    MergeActionType::MergeError => operator.expressions = action.expressions,
                    MergeActionType::MergeDoNothing => {}
                }
                planned.push(operator);
            }
            actions.push((condition, planned));
        }
        let estimate = self.recorded_estimate(&child);
        let operator = PhysicalMergeInto::new(
            child,
            table_types,
            actions,
            merge.row_id_start,
            merge.source_marker,
            merge.return_chunk,
        );
        for action in &operator.explain_children()[1..] {
            self.record_estimate(action, estimate);
        }
        Ok(Arc::new(operator))
    }

    /// A catalog statement run by [`PhysicalDdl`].
    fn ddl(
        &self,
        name: &'static str,
        types: Vec<LogicalType>,
        action: Arc<dyn DdlAction>,
    ) -> Result<PhysicalRef> {
        let context = self.context()?;
        Ok(Arc::new(PhysicalDdl::new(
            name,
            types,
            action,
            Arc::clone(&context.transaction),
        )))
    }

    fn plan_remote_merge(
        &self,
        merge: LogicalMergeInto,
        child: PhysicalRef,
        backend: &Arc<dyn roastedduck_catalog::backend::TableBackend>,
        buffered: bool,
    ) -> Result<PhysicalRef> {
        let context = self.context()?;
        backend.validate_merge(merge.return_chunk)?;
        let catalog = context.catalog(&merge.catalog)?;
        let catalog = catalog
            .backend()
            .ok_or_else(|| Error::internal("a table of a server in a catalog without one"))?;
        let EntryKind::Table(table) = &merge.table.kind else {
            return Err(Error::internal("MERGE target is not a table"));
        };
        let table_types = table
            .columns
            .iter()
            .map(|c| c.logical_type.clone())
            .collect::<Vec<_>>();
        let input_types = child.types().to_vec();
        let row_id = Expression::reference("", LogicalType::BIGINT, merge.row_id_start as u64);
        let mut actions = Vec::new();
        for (condition, clauses) in merge.actions {
            let mut planned = Vec::new();
            for action in clauses {
                let mut operator = MergeIntoOperator {
                    action_type: action.action_type,
                    condition: action.condition,
                    op: None,
                    expressions: Vec::new(),
                };
                let mutation = match action.action_type {
                    MergeActionType::MergeUpdate if action.columns.is_empty() => {
                        operator.action_type = MergeActionType::MergeDoNothing;
                        None
                    }
                    MergeActionType::MergeUpdate => {
                        let defaults: Vec<bool> = action
                            .expressions
                            .iter()
                            .map(|e| matches!(e.kind, ExpressionKind::Default))
                            .collect();
                        backend.validate_update(false, defaults.contains(&true))?;
                        operator.expressions = action
                            .expressions
                            .into_iter()
                            .map(|e| {
                                if matches!(e.kind, ExpressionKind::Default) {
                                    Expression::constant(Value::null(e.return_type))
                                } else {
                                    e
                                }
                            })
                            .collect();
                        operator.expressions.push(row_id.clone());
                        Some(RemoteModifyTarget::Update(action.columns, defaults))
                    }
                    MergeActionType::MergeDelete => {
                        backend.validate_delete(false)?;
                        Some(RemoteModifyTarget::Delete(merge.row_id_start))
                    }
                    MergeActionType::MergeInsert => {
                        backend.validate_insert(false)?;
                        operator.expressions = if action.column_index_map.is_empty() {
                            action.expressions
                        } else {
                            action
                                .column_index_map
                                .iter()
                                .enumerate()
                                .map(|(column, input)| match input {
                                    Some(input) => {
                                        action.expressions.get(*input).cloned().ok_or_else(|| {
                                            Error::internal("MERGE insert column out of range")
                                        })
                                    }
                                    None => merge
                                        .bound_defaults
                                        .get(column)
                                        .cloned()
                                        .ok_or_else(|| Error::internal("MERGE insert missing default")),
                                })
                                .collect::<Result<Vec<_>>>()?
                        };
                        Some(RemoteModifyTarget::Insert)
                    }
                    MergeActionType::MergeError => {
                        operator.expressions = action.expressions;
                        None
                    }
                    MergeActionType::MergeDoNothing => None,
                };
                if let Some(target) = mutation {
                    for expression in &mut operator.expressions {
                        let stored = catalog.stored_type(&expression.return_type);
                        let value = std::mem::replace(
                            expression,
                            Expression::constant(Value::null(LogicalType::SQLNULL)),
                        );
                        *expression = roastedduck_planner::function_binder::add_cast_to_type(
                            &context.client,
                            value,
                            &stored,
                            false,
                        )?;
                    }
                    let types = if operator.expressions.is_empty() {
                        input_types.clone()
                    } else {
                        operator
                            .expressions
                            .iter()
                            .map(|e| e.return_type.clone())
                            .collect()
                    };
                    let placeholder: PhysicalRef = Arc::new(PhysicalDummyScan::new(types));
                    operator.op = Some(remote_modify(context, placeholder, &merge.table, target, false)?);
                }
                planned.push(operator);
            }
            actions.push((condition, planned));
        }
        let inner: PhysicalRef = Arc::new(PhysicalMergeInto::new(
            child.clone(),
            table_types,
            actions,
            merge.row_id_start,
            merge.source_marker,
            false,
        ));
        if !buffered {
            return Ok(inner);
        }
        Ok(Arc::new(crate::operators::PhysicalBufferedModify::new(
            child, inner,
        )))
    }

    /// A duplicate-eliminated join: the left input is buffered by a delim sink that also
    /// computes the distinct correlated values the right side's delim gets scan
    /// (DuckDB's `PlanDelimJoin` + `PhysicalLeftDelimJoin`).
    fn plan_delim_join(
        &mut self,
        mut join: LogicalComparisonJoin,
        children: Vec<LogicalOperator>,
        types: Vec<LogicalType>,
    ) -> Result<PhysicalRef> {
        let mut children = children.into_iter();
        let (Some(mut left), Some(mut right)) = (children.next(), children.next()) else {
            return Err(Error::internal("delim join must have two inputs"));
        };
        let cardinalities = (left.estimate_cardinality(), right.estimate_cardinality());
        // DuckDB's `PhysicalRightDelimJoin` (flipped): the duplicate-eliminated input is
        // the right (build) side and the subquery side probes; else the left input is
        // duplicate eliminated and the subquery side builds.
        // The children are planned left to right, like DuckDB's `PlanComparisonJoin`.
        let flipped = join.delim_flipped;
        let shared = Arc::new(DelimShared::default());
        let (input, (subquery, delim_scans)) = if flipped {
            let subquery = self.plan_delim_side(left, &shared)?;
            (self.plan(right)?, subquery)
        } else {
            let input = self.plan(left)?;
            (input, self.plan_delim_side(right, &shared)?)
        };
        let Some(first_scan) = delim_scans.first() else {
            // No scan reads the duplicate-eliminated data: a plain join.
            let (left, right) = if flipped {
                (subquery, input)
            } else {
                (input, subquery)
            };
            return comparison_join::create_comparison_join(self, join, types, left, right, cardinalities);
        };
        self.delim_index += 1;
        for scan in &delim_scans {
            scan.set_delim_index(self.delim_index);
        }
        let distinct_estimate = self.recorded_estimate(&(Arc::clone(first_scan) as PhysicalRef));
        let input_types = input.types().to_vec();
        let duplicate_eliminated_columns = std::mem::take(&mut join.duplicate_eliminated_columns);
        // The DISTINCT groups by the duplicate-eliminated columns, by reference.
        let distinct_groups = duplicate_eliminated_columns
            .iter()
            .enumerate()
            .map(|(position, column)| match &column.kind {
                ExpressionKind::Reference(reference) => reference.index,
                _ => position as u64,
            })
            .collect();
        let delim = PhysicalDelimJoin::new(duplicate_eliminated_columns, &shared, Arc::clone(&input));
        let cached: PhysicalRef = Arc::new(PhysicalDelimScan::buffered_input(
            input_types,
            shared,
            delim,
            flipped,
        ));
        let (left, right) = if flipped {
            (subquery, cached)
        } else {
            (cached, subquery)
        };
        let plan = comparison_join::create_comparison_join(self, join, types, left, right, cardinalities)?;
        self.delim_explain.insert(
            explain::operator_key(plan.as_ref()),
            explain::DelimExplain {
                name: if flipped {
                    "RIGHT_DELIM_JOIN"
                } else {
                    "LEFT_DELIM_JOIN"
                },
                delim_index: self.delim_index,
                input,
                distinct_groups,
                distinct_estimate,
            },
        );
        Ok(plan)
    }

    /// Plans the side of a delim join whose delim gets read `shared`; returns it with
    /// its delim scans.
    fn plan_delim_side(
        &mut self,
        op: LogicalOperator,
        shared: &Arc<DelimShared>,
    ) -> Result<(PhysicalRef, Vec<Arc<PhysicalDelimScan>>)> {
        self.delim.push((Arc::clone(shared), self.external.len()));
        self.delim_scans.push(Vec::new());
        let plan = self.plan(op);
        self.delim.pop();
        let scans = self.delim_scans.pop().unwrap_or_default();
        Ok((plan?, scans))
    }

    /// Computes the groups, aggregate arguments and aggregate filters in a projection
    /// below the aggregate, which then reads them by reference (DuckDB's
    /// `ExtractAggregateExpressions`).
    fn extract_aggregate_expressions(
        &mut self,
        child: PhysicalRef,
        aggregates: &mut [BoundAggregateExpression],
        groups: &mut [Expression],
    ) -> PhysicalRef {
        let mut expressions = Vec::new();
        let mut extract = |expression: &mut Expression| {
            let reference =
                Expression::reference("", expression.return_type.clone(), expressions.len() as u64);
            expressions.push(std::mem::replace(expression, reference));
        };
        for group in groups.iter_mut() {
            extract(group);
        }
        for aggregate in aggregates.iter_mut() {
            for argument in &mut aggregate.children {
                extract(argument);
            }
            if let Some(filter) = &mut aggregate.filter {
                extract(filter);
            }
        }
        if expressions.is_empty() {
            return child;
        }
        let types = expressions
            .iter()
            .map(|expression| expression.return_type.clone())
            .collect();
        let estimate = self.recorded_estimate(&child);
        let projection: PhysicalRef = Arc::new(PhysicalProjection::new(types, expressions, child));
        self.record_estimate(&projection, estimate);
        projection
    }

    /// `DISTINCT` / `DISTINCT ON` (DuckDB's `CreatePlan(LogicalDistinct&)`): a hash
    /// aggregate grouped by the targets, with a `first` (ordered, for DISTINCT ON) of every
    /// other column, which the optimizer rewrites into `arg_min_null` of a sort key.
    fn plan_distinct(
        &mut self,
        mut groups: Vec<Expression>,
        order_by: Option<&BoundOrderModifier>,
        child: PhysicalRef,
    ) -> Result<PhysicalRef> {
        let types = child.types().to_vec();
        let group_count = groups.len();
        let mut group_by_references = HashMap::new();
        let mut aggregate_types = Vec::with_capacity(types.len());
        for (index, target) in groups.iter().enumerate() {
            if let ExpressionKind::Reference(reference) = &target.kind {
                group_by_references.insert(reference.index as usize, index);
            }
            aggregate_types.push(target.return_type.clone());
        }
        let client = self
            .context
            .as_ref()
            .and_then(|context| context.optimizer_client.clone());
        let mut requires_projection = types.len() != group_count;
        let mut aggregates = Vec::new();
        let mut projections = Vec::with_capacity(types.len());
        for (index, ty) in types.iter().enumerate() {
            if let Some(&group) = group_by_references.get(&index) {
                projections.push(Expression::reference("", ty.clone(), group as u64));
                requires_projection |= group != index;
                continue;
            }
            let mut first = Expression::new(
                ExpressionType::BoundAggregate,
                ty.clone(),
                ExpressionKind::Aggregate(Box::new(BoundAggregateExpression {
                    function: first_function::<false, false>(ty),
                    children: vec![Expression::reference("", ty.clone(), index as u64)],
                    bind_info: None,
                    aggr_type: AggregateType::NonDistinct,
                    filter: None,
                    order_bys: order_by.cloned(),
                    dropped_arguments: Vec::new(),
                })),
            );
            if let Some(client) = &client {
                // DuckDB's `OrderedAggregateOptimizer::Apply`.
                if let RuleOutcome::Replaced(rewritten) =
                    apply_ordered_aggregate(client, &mut first, &groups, None)?
                {
                    first = rewritten;
                }
            }
            let ExpressionKind::Aggregate(first) = first.kind else {
                return Err(Error::internal("DISTINCT ON aggregate is not an aggregate"));
            };
            projections.push(Expression::reference(
                "",
                ty.clone(),
                (group_count + aggregates.len()) as u64,
            ));
            aggregate_types.push(ty.clone());
            aggregates.push(bind_sorted_aggregate(*first, client.as_deref())?);
            requires_projection = true;
        }
        let child = self.extract_aggregate_expressions(child, &mut aggregates, &mut groups);
        let estimate = self.recorded_estimate(&child);
        let group_by: PhysicalRef = Arc::new(PhysicalHashAggregate::new(
            aggregate_types,
            groups,
            aggregates,
            Vec::new(),
            Vec::new(),
            child,
        )?);
        self.record_estimate(&group_by, estimate);
        if !requires_projection {
            return Ok(group_by);
        }
        let projection: PhysicalRef = Arc::new(PhysicalProjection::new(types, projections, group_by));
        self.record_estimate(&projection, estimate);
        Ok(projection)
    }

    /// Plans `op` and records its estimated cardinality for the planned operators.
    fn plan(&mut self, mut op: LogicalOperator) -> Result<PhysicalRef> {
        let estimate = op.estimate_cardinality();
        let changes = !self.external.is_empty()
            && (!op.repeatable_operator()
                || matches!(&op.kind, LogicalKind::CteRef { cte_index, .. }
                if self.working_tables.contains_key(cte_index))
                || op
                    .join_type()
                    .is_some_and(crate::operators::join::propagates_build_side));
        let plan = self.plan_operator(op)?;
        if changes {
            self.recursive_changes
                .insert(explain::operator_key(plan.as_ref()));
        }
        self.record_estimate(&plan, estimate);
        Ok(plan)
    }

    fn plan_operator(&mut self, mut op: LogicalOperator) -> Result<PhysicalRef> {
        let target = match &op.kind {
            LogicalKind::Insert(node) => Some(&node.table),
            LogicalKind::Delete(node) => Some(&node.table),
            LogicalKind::Update(node) => Some(&node.table),
            LogicalKind::MergeInto(node) => Some(&node.table),
            _ => None,
        };
        let provider_modify = target
            .is_some_and(|entry| matches!(&entry.kind, EntryKind::Table(table) if table.backend.is_some()))
            || match &op.kind {
                LogicalKind::CreateTable(info) => self.context()?.catalog(&info.catalog)?.backend().is_some(),
                _ => false,
            };
        let mut remote_scans = 0;
        if provider_modify {
            for child in &mut op.children {
                remote_scans += prepare_remote_modify(child)?;
            }
        }
        // A scan that starts after another one would see what the statement has changed by then.
        let buffered = remote_scans > 1;
        // Row sampling over a filtered scan or subquery stays above its input.
        // Calculate the rate before planning consumes the logical child.
        let system_rows = if let LogicalKind::Sample { sample_options } = &mut op.kind
            && sample_options.method == roastedduck_ast::SampleMethod::SystemSample
            && !sample_options.is_percentage
        {
            let input_rows = op
                .children
                .first_mut()
                .map_or(0, LogicalOperator::estimate_cardinality);
            Some(sample_options.set_system_row_rate(input_rows)?)
        } else {
            None
        };
        // After column binding and pruning, positions in a residual
        // filter can be mapped to the final physical scan columns.
        if let Some(client) = self
            .context
            .as_ref()
            .and_then(|ctx| ctx.optimizer_client.as_deref())
        {
            crate::operators::add_row_group_filters(&mut op, client);
        }
        let operator_type = op.operator_type();
        let LogicalOperator {
            kind,
            children,
            expressions,
            types,
            estimated_cardinality,
            ..
        } = op;
        // VALUES over a dummy scan is evaluated here, like DuckDB's foldable fast path.
        if let LogicalKind::ExpressionGet {
            expr_types,
            expressions: rows,
            ..
        } = &kind
            && children
                .first()
                .is_some_and(|child| matches!(child.kind, LogicalKind::DummyScan { .. }))
        {
            let row_count = rows.len() as u64;
            let chunks = evaluate_rows(expr_types, rows)?;
            let scan: PhysicalRef = Arc::new(PhysicalColumnDataScan::new(types, chunks.into()));
            // DuckDB's chunk scan of a folded VALUES list estimates its row count.
            self.record_estimate(&scan, row_count);
            return Ok(scan);
        }
        if let LogicalKind::ComparisonJoin(join) = &kind
            && join.operator_type == LogicalOperatorType::LogicalDelimJoin
        {
            let LogicalKind::ComparisonJoin(join) = kind else {
                unreachable!("matched above")
            };
            return self.plan_delim_join(*join, children, types);
        }
        if let LogicalKind::ComparisonJoin(join) = &kind
            && join.operator_type == LogicalOperatorType::LogicalComparisonJoin
        {
            let LogicalKind::ComparisonJoin(join) = kind else {
                unreachable!("matched above")
            };
            return self.plan_comparison_join(*join, children, types);
        }
        if let LogicalKind::ComparisonJoin(join) = &kind
            && join.operator_type == LogicalOperatorType::LogicalAsofJoin
        {
            let LogicalKind::ComparisonJoin(join) = kind else {
                unreachable!("matched above")
            };
            return self.plan_asof_join(*join, children, types);
        }
        if let LogicalKind::Explain {
            explain_type,
            explain_format,
            logical_plan_unopt,
            ..
        } = kind
        {
            let [child] = <[LogicalOperator; 1]>::try_from(children)
                .map_err(|_| Error::internal("EXPLAIN must have one child"))?;
            return self.plan_explain(explain_type, explain_format, logical_plan_unopt, child, types);
        }
        if let LogicalKind::DelimGet { .. } = &kind {
            let (shared, depth) = self
                .delim
                .last()
                .cloned()
                .ok_or_else(|| Error::internal("delim get outside a delim join"))?;
            let external = self.read_from(&(Arc::clone(&shared) as Arc<dyn SinkData>), depth);
            let scan = Arc::new(PhysicalDelimScan::new(types, shared, external));
            if let Some(scans) = self.delim_scans.last_mut() {
                scans.push(Arc::clone(&scan));
            }
            return Ok(scan);
        }
        match kind {
            LogicalKind::MaterializedCte {
                table_index, ctename, ..
            } => {
                let [mut definition, query] = two_children(children, "CTE")?;
                // EXPLAIN has its own fixed cardinality. The CTE producer's
                // estimate is still needed to select the execution mode.
                let estimate = definition.estimate_cardinality();
                definition.estimated_cardinality = Some(estimate);
                let body_has_side_effects = definition.has_side_effects();
                // A downstream LIMIT can cancel a streaming producer. Recursive
                // CTEs that were not inlined must finish before the first read.
                let allow_exchange = self.external.is_empty()
                    && !definition.contains_operator(LogicalOperatorType::LogicalRecursiveCte)
                    && !query.contains_operator(LogicalOperatorType::LogicalRecursiveCte);
                let definition = self.plan(definition)?;
                // Plan the definition first. The consumers use its ordering
                // and batch capabilities when choosing LIMIT and insert sinks.
                let (threads, preserve) = self
                    .context
                    .as_ref()
                    .map_or((1, true), |ctx| (ctx.threads, ctx.preserve_insertion_order));
                let ordered = order_preservation::preserve_insertion_order(definition.as_ref(), preserve);
                let order = if ordered {
                    order_preservation::order_preservation_recursive(definition.as_ref())
                } else {
                    crate::operator::OrderPreservationType::NoOrder
                };
                let batches = ordered && order_preservation::use_batch_index(definition.as_ref(), threads);
                let data = Arc::new(CteData::materialized(order, batches, allow_exchange));
                self.materialized
                    .insert(table_index, (Arc::clone(&data), self.external.len()));
                let query = self.plan(query)?;
                return Ok(PhysicalCte::new(
                    ctename,
                    table_index,
                    &data,
                    definition,
                    query,
                    body_has_side_effects,
                ));
            }
            LogicalKind::RecursiveCte {
                ctename,
                table_index,
                union_all,
                key_targets,
                payload_aggregates,
                default_collation,
                ref_recurring,
                ..
            } => {
                // `distinct_idx`: the key columns, as references into the CTE's columns.
                let key_columns = if key_targets.is_empty() {
                    None
                } else {
                    Some(
                        key_targets
                            .iter()
                            .map(|target| match &target.kind {
                                ExpressionKind::Reference(reference) => usize::try_from(reference.index)
                                    .map_err(|_| Error::internal("USING KEY column out of range")),
                                _ => Err(Error::internal("USING KEY target is not a column reference")),
                            })
                            .collect::<Result<Vec<_>>>()?,
                    )
                };
                let [anchor, recursive] = two_children(children, "recursive CTE")?;
                let key_columns = if let Some(columns) = key_columns {
                    let mut client = self.context.as_ref().map(|ctx| Arc::clone(&ctx.client));
                    if let Some(context) = &mut client
                        && context.config.default_collation != default_collation
                    {
                        Arc::make_mut(context).config.default_collation = default_collation;
                    }
                    let client = client.as_deref();
                    let keys = columns
                        .iter()
                        .zip(&key_targets)
                        .map(|(&i, key)| collated_reference(client, &key.return_type, i))
                        .collect::<Result<_>>()?;
                    Some(crate::operators::RecursiveKeys::new(
                        client,
                        &columns,
                        keys,
                        &types,
                        payload_aggregates,
                    )?)
                } else {
                    None
                };
                let working_types = if union_all {
                    anchor.types.clone()
                } else {
                    types.clone()
                };
                let working_table = Arc::new(CteData::default());
                self.working_tables
                    .insert(table_index, (Arc::clone(&working_table), working_types));
                let recurring_table = Arc::new(CteData::recurring(key_columns.as_ref()));
                self.recurring_tables
                    .insert(table_index, (Arc::clone(&recurring_table), types.clone()));
                self.external.push(Vec::new());
                let parts = self
                    .plan(anchor)
                    .and_then(|anchor| Ok((anchor, self.plan(recursive)?)));
                let external = self.external.pop().unwrap_or_default();
                let (anchor, recursive) = parts?;
                return Ok(Arc::new(PhysicalRecursiveCte::new(
                    (ctename, table_index),
                    types,
                    union_all,
                    working_table,
                    [anchor, recursive],
                    external,
                    key_columns,
                    ref_recurring.then_some(recurring_table),
                    self.recursive_changes.clone(),
                )));
            }
            LogicalKind::CteRef {
                cte_index,
                chunk_types,
                is_recurring,
                ..
            } => {
                if let Some((data, depth)) = self.materialized.get(&cte_index).cloned() {
                    let external = self.read_from(&(Arc::clone(&data) as Arc<dyn SinkData>), depth);
                    return Ok(Arc::new(PhysicalCteScan::new(
                        chunk_types,
                        data,
                        external,
                        cte_index,
                    )));
                }
                let tables = if is_recurring {
                    &self.recurring_tables
                } else {
                    &self.working_tables
                };
                if is_recurring && !tables.contains_key(&cte_index) {
                    return Err(Error::invalid_input(
                        "RECURRING can only be used with USING KEY in recursive CTE.",
                    ));
                }
                let (data, types) = tables
                    .get(&cte_index)
                    .ok_or_else(|| Error::invalid_input("Referenced recursive CTE does not exist."))?;
                return Ok(Arc::new(PhysicalCteScan::working_table(
                    types.clone(),
                    Arc::clone(data),
                    cte_index,
                    is_recurring,
                )));
            }
            _ => {}
        }
        let has_children = !children.is_empty();
        let mut children = children
            .into_iter()
            .map(|child| self.plan(child))
            .collect::<Result<Vec<_>>>()?
            .into_iter();
        let mut next_child = |what: &str| {
            children
                .next()
                .ok_or_else(|| Error::internal(format!("{what} without input")))
        };
        let plan: PhysicalRef = match kind {
            LogicalKind::DummyScan { .. } => Arc::new(PhysicalDummyScan::new(types)),
            LogicalKind::EmptyResult { .. } => Arc::new(PhysicalColumnDataScan::empty_result(types)),
            LogicalKind::ChunkGet {
                collection,
                column_ids,
                ..
            } => Arc::new(PhysicalColumnDataScan::projected(types, collection, column_ids)),
            LogicalKind::Get(get) if get.is_native_table() => {
                let entry = get
                    .table
                    .clone()
                    .ok_or_else(|| Error::internal("base table scan without a table"))?;
                self.plan_table_scan(&get, &entry, types)?
            }
            LogicalKind::Insert(insert) => self.plan_insert(&insert, next_child("insert")?, buffered)?,
            LogicalKind::Delete(delete) => {
                self.plan_delete(&delete, &expressions, next_child("delete")?, buffered)?
            }
            LogicalKind::Update(update) => {
                self.plan_update(*update, expressions, next_child("update")?, buffered)?
            }
            LogicalKind::MergeInto(merge) => self.plan_merge_into(*merge, next_child("merge")?, buffered)?,
            LogicalKind::CopyToFile(copy) => {
                plan_copy_to_file(*copy, next_child("copy")?, self.context.as_ref())?
            }
            LogicalKind::SecureView(view) => {
                let view = *view;
                Arc::new(crate::operators::PhysicalSecureView::new(
                    next_child("secure view")?,
                    view.view_name,
                    view.pushed_filters,
                ))
            }
            LogicalKind::Vacuum(vacuum) => {
                if matches!(&vacuum.table.kind, EntryKind::Table(table) if table.storage.is_none()) {
                    return Err(Error::not_implemented(
                        "Vacuum is only implemented for DuckDB tables",
                    ));
                }
                Arc::new(crate::operators::PhysicalVacuum::new(
                    next_child("vacuum")?,
                    table_storage(&vacuum.table)?,
                    vacuum.column_id_map,
                ))
            }
            LogicalKind::Export(export) => {
                let context = self.context()?;
                let catalog = context.catalog(&export.catalog)?;
                let child = next_child("export").ok();
                Arc::new(
                    crate::operators::PhysicalExport::new(
                        child,
                        *export,
                        catalog,
                        Arc::clone(&context.transaction),
                    )
                    .with_client(context.client.function_client.clone()),
                )
            }
            LogicalKind::CreateTable(info) => {
                let context = self.context()?;
                let info = *info;
                let catalog = context.catalog(&info.catalog)?;
                // Nothing is computed for a table that is there already: creating it does
                // nothing or fails.
                let exists = children.len() > 0
                    && info.info.on_conflict != roastedduck_ast::OnCreateConflict::ReplaceOnConflict
                    && catalog
                        .lookup_entry(
                            &context.client.function_client,
                            &context.transaction,
                            roastedduck_catalog::CatalogType::Table,
                            &info.schema,
                            &created_table(&info.info)?.table,
                        )?
                        .is_some();
                let query = children.next().filter(|_| !exists);
                if let Some(backend) = catalog.backend() {
                    let plan = match &query {
                        Some(_) => backend.create_table_as_plan(&info.info)?,
                        None => None,
                    };
                    match (query, plan) {
                        (Some(query), Some(plan)) => remote_insert(context, plan, query)?,
                        (Some(query), None) => {
                            // The table that is replaced may be one that the query reads.
                            let replaces =
                                info.info.on_conflict == roastedduck_ast::OnCreateConflict::ReplaceOnConflict;
                            let buffered = buffered || replaces && remote_scans > 0;
                            let rows = cast_to_stored_types(context, &catalog, query)?;
                            Arc::new(
                                crate::operators::PhysicalRemoteModify::create_table_as(
                                    rows,
                                    catalog,
                                    info.info,
                                    context.transaction.clone(),
                                    context.client.function_client.clone(),
                                )
                                .with_buffered_input(buffered),
                            )
                        }
                        (None, _) => self.ddl(
                            "CREATE_TABLE",
                            types,
                            Arc::new(crate::operators::BackendCreateAction {
                                catalog,
                                info: info.info,
                                client: context.client.function_client.clone(),
                            }),
                        )?,
                    }
                } else {
                    let io = Arc::clone(catalog.io()?);
                    // The table a `CREATE OR REPLACE` drops stops referencing the tables of
                    // its foreign keys, as with `DROP TABLE`.
                    let replaced =
                        if info.info.on_conflict == roastedduck_ast::OnCreateConflict::ReplaceOnConflict {
                            crate::operators::replaced_table_references(
                                &context.client,
                                &catalog,
                                &context.transaction,
                                &info.schema,
                                &created_table(&info.info)?.table,
                            )?
                        } else {
                            Vec::new()
                        };
                    let creator = Arc::new(CatalogTableCreator {
                        catalog,
                        schema: info.schema,
                        info: info.info,
                        io,
                        replaced,
                    });
                    match query {
                        Some(query) => insert_operator(
                            context,
                            query,
                            InsertTarget::Create(creator),
                            TableConstraints::default(),
                            false,
                            true,
                        ),
                        None => Arc::new(PhysicalCreateTable::new(
                            creator,
                            Arc::clone(&context.transaction),
                        )),
                    }
                }
            }
            LogicalKind::Create { info, .. }
                if self.context()?.catalog(&info.catalog)?.backend().is_some() =>
            {
                let context = self.context()?;
                self.ddl(
                    "CREATE",
                    types,
                    Arc::new(crate::operators::BackendCreateAction {
                        catalog: context.catalog(&info.catalog)?,
                        client: context.client.function_client.clone(),
                        info: *info,
                    }),
                )?
            }
            LogicalKind::Create { operator_type, info } => {
                let catalog = self.context()?.catalog(&info.catalog)?;
                let info = *info;
                match operator_type {
                    LogicalOperatorType::LogicalCreateSchema => self.ddl(
                        "CREATE_SCHEMA",
                        types,
                        Arc::new(CreateSchemaAction { catalog, info }),
                    )?,
                    LogicalOperatorType::LogicalCreateView => {
                        self.ddl("CREATE_VIEW", types, Arc::new(CreateViewAction { catalog, info }))?
                    }
                    LogicalOperatorType::LogicalCreateSequence => self.ddl(
                        "CREATE_SEQUENCE",
                        types,
                        Arc::new(CreateSequenceAction { catalog, info }),
                    )?,
                    LogicalOperatorType::LogicalCreateType => match children.next() {
                        Some(query) => Arc::new(PhysicalCreateType::new(
                            catalog,
                            info,
                            query,
                            Arc::clone(&self.context()?.transaction),
                        )),
                        None => self.ddl(
                            "CREATE_TYPE",
                            types,
                            Arc::new(CreateEntryAction { catalog, info }),
                        )?,
                    },
                    LogicalOperatorType::LogicalCreateMacro => self.ddl(
                        "CREATE_MACRO",
                        types,
                        Arc::new(CreateEntryAction { catalog, info }),
                    )?,
                    LogicalOperatorType::LogicalCreateTrigger => self.ddl(
                        "CREATE_TRIGGER",
                        types,
                        Arc::new(crate::operators::CreateTriggerAction { catalog, info }),
                    )?,
                    other => return Err(not_implemented(other)),
                }
            }
            LogicalKind::CreateIndex(create)
                if self.context()?.catalog(&create.info.catalog)?.backend().is_some() =>
            {
                let context = self.context()?;
                self.ddl(
                    "CREATE_INDEX",
                    types,
                    Arc::new(crate::operators::BackendCreateAction {
                        catalog: context.catalog(&create.info.catalog)?,
                        client: context.client.function_client.clone(),
                        info: create.info,
                    }),
                )?
            }
            LogicalKind::CreateIndex(create) => {
                let create = *create;
                let context = self.context()?;
                let action = CreateIndexAction {
                    client: Arc::clone(&context.client.function_client),
                    catalog: context.catalog(&create.info.catalog)?,
                    info: create.info,
                    table: create.table,
                    expressions: create.expressions,
                };
                // An index that exists already is not built (`CreatePlan(LogicalCreateIndex
                // &)`): with IF NOT EXISTS, the statement returns its dummy scan's row,
                // whose count DuckDB leaves as allocated (0).
                if action.exists(&context.transaction)? {
                    Arc::new(PhysicalDummyScan::with_row(types, vec![Value::bigint(0)]))
                } else {
                    action.check()?;
                    self.ddl("CREATE_INDEX", types, Arc::new(action))?
                }
            }
            LogicalKind::Alter(alter)
                if alter.info.is_some() && self.context()?.catalog(&alter.catalog)?.backend().is_some() =>
            {
                let context = self.context()?;
                self.ddl(
                    "ALTER",
                    types,
                    Arc::new(crate::operators::BackendAlterAction {
                        catalog: context.catalog(&alter.catalog)?,
                        client: context.client.function_client.clone(),
                        info: *alter
                            .info
                            .ok_or_else(|| Error::internal("Remote ALTER without info"))?,
                    }),
                )?
            }
            LogicalKind::Alter(alter) => {
                let alter = *alter;
                let context = self.context()?;
                let catalog = context.catalog(&alter.catalog)?;
                self.ddl(
                    "ALTER",
                    types,
                    Arc::new(AlterEntryAction {
                        catalog,
                        schema: alter.schema,
                        entry: alter.entry,
                        action: alter.action,
                        dependents_allowed: alter.dependents_allowed,
                        build: crate::operators::build_options(&context.client.function_client),
                        info: alter.info,
                        dependencies: alter.dependencies,
                    }),
                )?
            }
            // DuckDB 2.0 reads an unknown catalog as the first schema of a nested schema path in
            // the default catalog: the entry's lookup in the binder reported it, `IF EXISTS`
            // drops nothing and a schema names its missing parent.
            LogicalKind::Drop(info) if self.context()?.catalog(&info.catalog).is_err() => {
                if info.if_not_found != roastedduck_ast::OnEntryNotFound::ReturnNull {
                    return Err(Error::catalog(roastedduck_common::byte_format!(
                        "Schema with name {} does not exist!",
                        info.catalog
                    )));
                }
                self.ddl("DROP", types, Arc::new(crate::operators::NoAction))?
            }
            LogicalKind::Drop(info) if self.context()?.catalog(&info.catalog)?.backend().is_some() => {
                let context = self.context()?;
                self.ddl(
                    "DROP",
                    types,
                    Arc::new(crate::operators::BackendDropAction {
                        catalog: context.catalog(&info.catalog)?,
                        client: context.client.function_client.clone(),
                        info: *info,
                    }),
                )?
            }
            LogicalKind::Drop(info) => {
                let context = self.context()?;
                let catalog = context.catalog(&info.catalog)?;
                let referenced_dependencies = crate::operators::dropped_table_references(
                    &context.client,
                    &catalog,
                    &context.transaction,
                    &info,
                )?;
                self.ddl(
                    "DROP",
                    types,
                    Arc::new(DropAction {
                        catalog,
                        info: *info,
                        referenced_dependencies,
                    }),
                )?
            }
            LogicalKind::Get(get) if has_children => {
                // A table in-out function over its arguments' rows (`CreatePlan(LogicalGet &)`
                // with children); the binder already cast the input to the function's types.
                let child = next_child("table in-out function")?;
                let column_ids = get.column_ids.iter().map(|column| column.index).collect();
                Arc::new(crate::operators::PhysicalTableInOutFunction::new(
                    types,
                    get.function,
                    get.bind_data,
                    column_ids,
                    get.projected_input,
                    get.ordinality_index,
                    child,
                )?)
            }
            LogicalKind::Get(mut get)
                if (get.function.scan.is_some() || get.function.parallel_scan.is_some())
                    && (get.projection_ids.is_empty() || get.function.pushdown_filters.is_some()) =>
            {
                let selected = scan_all_columns(&mut get);
                let scan_types = if selected.is_some() {
                    get.returned_types.clone()
                } else {
                    types.clone()
                };
                let column_ids: Vec<u64> = get.column_ids.iter().map(|column| column.index).collect();
                let explain = crate::operators::ScanExplainInfo {
                    table: ByteString::new(),
                    column_names: get
                        .column_ids
                        .iter()
                        .map(|column| column.name(get.column_name(column)))
                        .collect(),
                    projection_names: projection_names(&get)?,
                    virtual_columns: get
                        .column_ids
                        .iter()
                        .enumerate()
                        .filter(|(_, column)| column.index >= get.names.len() as u64)
                        .map(|(position, _)| position)
                        .collect(),
                    sample_method: None,
                    file_filters: get.file_filters.explain_params(),
                };
                // Filters pushed into the scan are applied by the function itself.
                let filters = table_filter_set(&get, self.context.as_ref());
                let mut bind_data = get.bind_data;
                if let (Some(filters), Some(pushdown), Some(data)) =
                    (&filters, &get.function.pushdown_filters, &bind_data)
                {
                    bind_data = Some(pushdown(
                        data.as_ref(),
                        &column_ids,
                        filters as &dyn std::any::Any,
                    )?);
                }
                let projection = get.projection_ids.iter().map(|&id| id as usize).collect();
                let scan: PhysicalRef = Arc::new(
                    PhysicalTableScan::new(scan_types, get.function, bind_data, column_ids)
                        .with_column_indexes(get.column_ids)
                        .with_projection(projection)
                        .with_filters(filters)
                        .with_dynamic_filters(get.dynamic_filters)
                        .with_explain_info(explain),
                );
                match selected {
                    Some(columns) => Arc::new(PhysicalProjection::new(types, columns, scan)),
                    None => scan,
                }
            }
            LogicalKind::Projection { .. } => {
                let child = next_child("projection")?;
                // A projection of the child's columns in order is omitted (DuckDB's
                // `CreatePlan(LogicalProjection &)`).
                let omit = child.types().len() == types.len()
                    && expressions.iter().enumerate().all(|(i, expression)| {
                        matches!(&expression.kind, ExpressionKind::Reference(reference) if reference.index == i as u64)
                            && types[i].equals_including_collation(&child.types()[i])
                    });
                if omit {
                    child
                } else {
                    Arc::new(PhysicalProjection::new(types, expressions, child))
                }
            }
            LogicalKind::Filter { projection_map } if expressions.is_empty() && projection_map.is_empty() => {
                next_child("filter")?
            }
            LogicalKind::Filter { projection_map } => {
                let child = next_child("filter")?;
                let is_empty_filter = expressions.is_empty();
                let mut expressions = expressions;
                let predicate = if expressions.len() == 1 {
                    expressions.remove(0)
                } else {
                    Expression::new(
                        ExpressionType::ConjunctionAnd,
                        LogicalType::BOOLEAN,
                        ExpressionKind::Conjunction(BoundConjunctionExpression {
                            children: expressions,
                        }),
                    )
                };
                if projection_map.is_empty() {
                    Arc::new(PhysicalFilter::new(types, predicate, child))
                } else {
                    // The filter keeps its input's columns; a projection then selects the
                    // mapped ones (DuckDB's `CreatePlan(LogicalFilter&)`).
                    let input_types = child.types().to_vec();
                    // Without predicates only the projection remains.
                    let filter: PhysicalRef = if is_empty_filter {
                        child
                    } else {
                        Arc::new(PhysicalFilter::new(input_types.clone(), predicate, child))
                    };
                    let select_list = projection_map
                        .iter()
                        .map(|&index| {
                            input_types
                                .get(index as usize)
                                .map(|ty| Expression::reference("", ty.clone(), index))
                                .ok_or_else(|| Error::internal("filter projection map out of range"))
                        })
                        .collect::<Result<Vec<_>>>()?;
                    Arc::new(PhysicalProjection::new(types, select_list, filter))
                }
            }
            LogicalKind::Aggregate(aggregate) => {
                let child = next_child("aggregate")?;
                let mut aggregates = expressions
                    .into_iter()
                    .map(|expression| match expression.kind {
                        ExpressionKind::Aggregate(aggregate) => bind_sorted_aggregate(
                            *aggregate,
                            self.context.as_ref().map(|context| &*context.client),
                        ),
                        _ => Err(Error::internal(format!(
                            "non-aggregate {expression} in an aggregate operator"
                        ))),
                    })
                    .collect::<Result<Vec<_>>>()?;
                let LogicalAggregate {
                    mut groups,
                    grouping_sets,
                    grouping_functions,
                    group_stats,
                    ..
                } = *aggregate;
                let child = self.extract_aggregate_expressions(child, &mut aggregates, &mut groups);
                if !groups.is_empty()
                    && let Some(partitions) = partitioned_aggregate_columns(
                        &groups,
                        &grouping_sets,
                        &grouping_functions,
                        &aggregates,
                        &child,
                    )
                {
                    return Ok(Arc::new(PhysicalPartitionedAggregate::new(
                        types, aggregates, groups, partitions, child,
                    )));
                }
                if !groups.is_empty()
                    && grouping_sets.len() <= 1
                    && grouping_functions.is_empty()
                    && let Some((minima, required_bits)) = perfect_hash_groups(
                        &groups,
                        &group_stats,
                        &aggregates,
                        self.join_settings().perfect_ht_threshold,
                    )
                {
                    return Ok(Arc::new(PhysicalPerfectHashAggregate::new(
                        types,
                        groups,
                        aggregates,
                        minima,
                        required_bits,
                        child,
                    )));
                }
                if !groups.is_empty()
                    || grouping_sets.len() > 1
                    || aggregates
                        .iter()
                        .any(|aggregate| !aggregate.function.ops.has_simple_update())
                {
                    return Ok(Arc::new(
                        PhysicalHashAggregate::new(
                            types,
                            groups,
                            aggregates,
                            grouping_sets,
                            grouping_functions,
                            child,
                        )?
                        .with_group_stats(&group_stats),
                    ));
                }
                Arc::new(PhysicalUngroupedAggregate::new(types, aggregates, child)?)
            }
            LogicalKind::Limit { limit, offset, .. } => {
                let child = next_child("limit")?;
                if matches!(
                    limit,
                    BoundLimitNode::ConstantPercentage(_) | BoundLimitNode::ExpressionPercentage(_)
                ) {
                    Arc::new(PhysicalLimitPercent::new(types, limit, offset, child))
                } else {
                    self.plan_limit(types, limit, offset, child)?
                }
            }
            LogicalKind::Order {
                orders,
                projection_map,
            } => {
                let projections = projection_map.iter().map(|&index| index as usize).collect();
                Arc::new(PhysicalOrder::new(
                    types,
                    orders,
                    projections,
                    next_child("order")?,
                ))
            }
            LogicalKind::TopN {
                orders,
                limit,
                offset,
                dynamic_filter,
                ..
            } => Arc::new(PhysicalTopN::new(
                types,
                orders,
                limit,
                offset,
                dynamic_filter,
                next_child("top n")?,
            )),
            LogicalKind::PositionalJoin => {
                let left = next_child("positional join")?;
                let right = next_child("positional join")?;
                Arc::new(crate::operators::PhysicalPositionalJoin::new(types, left, right))
            }
            LogicalKind::CrossProduct => {
                let left = next_child("cross product")?;
                let right = next_child("cross product")?;
                Arc::new(PhysicalCrossProduct::new(types, left, right))
            }
            LogicalKind::AnyJoin {
                join_type,
                condition,
                left_projection_map,
                right_projection_map,
                ..
            } => {
                let left = next_child("join")?;
                let right = next_child("join")?;
                if left_projection_map.is_empty() && right_projection_map.is_empty() {
                    Arc::new(PhysicalBlockwiseNLJoin::new(
                        types, join_type, *condition, left, right,
                    )?)
                } else {
                    // The blockwise join emits whole input rows: a projection selects the
                    // mapped columns of each side.
                    let (join_types, select_list) = comparison_join::projection_map_selection(
                        join_type,
                        left.types(),
                        right.types(),
                        &left_projection_map,
                        &right_projection_map,
                    )?;
                    let join: PhysicalRef = Arc::new(PhysicalBlockwiseNLJoin::new(
                        join_types, join_type, *condition, left, right,
                    )?);
                    Arc::new(PhysicalProjection::new(types, select_list, join))
                }
            }
            LogicalKind::SetOperation {
                operator_type,
                setop_all,
                allow_out_of_order,
                ..
            } => {
                if operator_type != LogicalOperatorType::LogicalUnion {
                    let (Some(left), Some(right)) = (children.next(), children.next()) else {
                        return Err(Error::internal(
                            "EXCEPT / INTERSECT must have exactly two children",
                        ));
                    };
                    let client = self.context.as_ref().map(|context| &*context.client);
                    return except_or_intersect(client, operator_type, setop_all, types, left, right);
                }
                let inputs = children.by_ref().collect();
                let plan: PhysicalRef = Arc::new(PhysicalUnion::new(types.clone(), inputs, allow_out_of_order));
                if setop_all {
                    plan
                } else {
                    distinct_on_all_columns(types, plan)?
                }
            }
            LogicalKind::Window { .. } => {
                let child = next_child("window")?;
                let estimate = estimated_cardinality.unwrap_or(0) as usize;
                window::plan_window(types, expressions, estimate, child)?
            }
            LogicalKind::ExpressionGet {
                expressions: rows, ..
            } => Arc::new(PhysicalExpressionScan::new(
                types,
                rows,
                next_child("expression get")?,
            )),
            LogicalKind::Sample { mut sample_options } => {
                let child = next_child("sample")?;
                if sample_options.seed.is_none() {
                    // Planned without a client: an unseeded sample.
                    let mut random = roastedduck_function::random::RandomEngine::default();
                    sample_options.seed = Some(u64::from(random.next_random_integer()));
                }
                if sample_options.method == roastedduck_ast::SampleMethod::ReservoirSample {
                    Arc::new(PhysicalReservoirSample::new(types, *sample_options, child))
                } else {
                    if !sample_options.is_percentage && system_rows.is_none() {
                        return Err(Error::parser(
                            "Sample method Bernoulli cannot be used with a discrete sample count, either switch \
                             to reservoir sampling or use a sample_size",
                        ));
                    }
                    let sample: PhysicalRef = Arc::new(PhysicalStreamingSample::new(
                        types.clone(),
                        &sample_options,
                        child,
                        system_rows,
                    )?);
                    if let Some(rows) = system_rows {
                        self.record_estimate(&sample, estimated_cardinality.unwrap_or(0));
                        self.plan_limit(
                            types,
                            BoundLimitNode::ConstantValue(rows),
                            BoundLimitNode::Unset,
                            sample,
                        )?
                    } else {
                        sample
                    }
                }
            }
            LogicalKind::Pivot { bound_pivot, .. } => {
                Arc::new(PhysicalPivot::new(types, next_child("pivot")?, *bound_pivot)?)
            }
            LogicalKind::Unnest { .. } => {
                Arc::new(PhysicalUnnest::new(types, expressions, next_child("unnest")?)?)
            }
            LogicalKind::Distinct {
                distinct_targets,
                order_by,
                ..
            } => self.plan_distinct(distinct_targets, order_by.as_ref(), next_child("distinct")?)?,
            _ => return Err(not_implemented(operator_type)),
        };
        Ok(plan)
    }
}

/// `EXCEPT` as an anti join and `INTERSECT` as a semi join on all columns compared with
/// `IS NOT DISTINCT FROM` under the columns' collations, then made distinct (DuckDB's
/// `CreatePlan(LogicalSetOperation&)`).
fn except_or_intersect(
    client: Option<&roastedduck_planner::ClientContext>,
    operator_type: LogicalOperatorType,
    setop_all: bool,
    types: Vec<LogicalType>,
    left: PhysicalRef,
    right: PhysicalRef,
) -> Result<PhysicalRef> {
    if left.types() != right.types() {
        return Err(Error::invalid_input("Type mismatch for SET OPERATION"));
    }
    // A collation of either side applies, as for UNION, but it can be missing from an input (when
    // the projection of a COLLATE was removed) or from the operator, whose types are the left ones.
    let column_types: Vec<LogicalType> = left
        .types()
        .iter()
        .zip(right.types())
        .enumerate()
        .map(|(index, (left, right))| {
            let ty = LogicalType::force_max_logical_type(left, right);
            match types.get(index) {
                Some(result) if result.id() == ty.id() => LogicalType::force_max_logical_type(result, &ty),
                _ => ty,
            }
        })
        .collect();
    let mut conditions: Vec<JoinCondition> = column_types
        .iter()
        .enumerate()
        .map(|(index, ty)| {
            Ok(JoinCondition {
                left: collated_reference(client, ty, index)?,
                right: collated_reference(client, ty, index)?,
                comparison: ExpressionType::CompareNotDistinctFrom,
            })
        })
        .collect::<Result<_>>()?;
    // EXCEPT ALL / INTERSECT ALL number the duplicates on each side and also join on the
    // numbers, for bag semantics.
    let (left, right, join_types) = if setop_all {
        conditions.push(JoinCondition {
            left: Expression::reference("", LogicalType::BIGINT, column_types.len() as u64),
            right: Expression::reference("", LogicalType::BIGINT, column_types.len() as u64),
            comparison: ExpressionType::CompareNotDistinctFrom,
        });
        let mut join_types = types.clone();
        join_types.push(LogicalType::BIGINT);
        (
            window::partitioned_row_number(client, &column_types, left)?,
            window::partitioned_row_number(client, &column_types, right)?,
            join_types,
        )
    } else {
        (left, right, types.clone())
    };
    let join_type = if operator_type == LogicalOperatorType::LogicalExcept {
        JoinType::Anti
    } else {
        JoinType::Semi
    };
    let join: PhysicalRef = Arc::new(PhysicalHashJoin::new(
        join_types,
        join_type,
        conditions,
        &[],
        &[],
        Vec::new(),
        true,
        left,
        right,
    )?);
    if setop_all {
        // Drop the row numbers again.
        let select_list = column_types
            .iter()
            .enumerate()
            .map(|(index, ty)| Expression::reference("", ty.clone(), index as u64))
            .collect();
        return Ok(Arc::new(PhysicalProjection::new(types, select_list, join)));
    }
    distinct_on_all_columns(types, join)
}

/// A reference to column `index` under the collation of `ty` (`PushCollation`); plans
/// without a client compare binary.
pub(crate) fn collated_reference(
    client: Option<&roastedduck_planner::ClientContext>,
    ty: &LogicalType,
    index: usize,
) -> Result<Expression> {
    let reference = Expression::reference("", ty.clone(), index as u64);
    match client {
        Some(client) => roastedduck_planner::collation_binding::push_collation(client, reference, ty),
        None => Ok(reference),
    }
}

/// `DISTINCT` / `DISTINCT ON` (DuckDB's `CreatePlan(LogicalDistinct&)`): one group per
/// distinct target; every other column becomes a `first` aggregate (ordered by the
/// `ORDER BY` of a `DISTINCT ON`), and a projection restores the column order.
fn two_children(children: Vec<LogicalOperator>, what: &str) -> Result<[LogicalOperator; 2]> {
    <[LogicalOperator; 2]>::try_from(children)
        .map_err(|_| Error::internal(format!("{what} must have two inputs")))
}

/// A `GROUP BY` on every column without aggregates: removes duplicate rows
/// (DuckDB plans `UNION` and `DISTINCT` this way).
fn distinct_on_all_columns(types: Vec<LogicalType>, child: PhysicalRef) -> Result<PhysicalRef> {
    let groups = types
        .iter()
        .enumerate()
        .map(|(index, ty)| Expression::reference("", ty.clone(), index as u64))
        .collect();
    Ok(Arc::new(PhysicalHashAggregate::new(
        types,
        groups,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        child,
    )?))
}

/// Replaces an aggregate with `ORDER BY` arguments by its sorted wrapper (DuckDB's
/// `FunctionBinder::BindSortedAggregate`, called from `ExtractAggregateExpressions`).
/// The columns of the source that partition the input by the groups, if a partitioned
/// aggregate can compute the aggregate (DuckDB's `CanUsePartitionedAggregate`): a single
/// grouping set of plain column references, no DISTINCT aggregates, and a table function
/// scan, below projections of column references and filters, whose batches hold a single
/// value of those columns.
fn partitioned_aggregate_columns(
    groups: &[Expression],
    grouping_sets: &[GroupingSet],
    grouping_functions: &[Vec<u64>],
    aggregates: &[BoundAggregateExpression],
    child: &PhysicalRef,
) -> Option<Vec<u64>> {
    if grouping_sets.len() > 1
        || !grouping_functions.is_empty()
        || aggregates.iter().any(BoundAggregateExpression::is_distinct)
    {
        return None;
    }
    let reference_index = |expression: &Expression| match &expression.kind {
        ExpressionKind::Reference(reference) => Some(reference.index),
        _ => None,
    };
    let mut partition_columns = groups.iter().map(reference_index).collect::<Option<Vec<_>>>()?;
    // Walk down to the source operator.
    let mut current: &dyn PhysicalOperator = child.as_ref();
    let table_scan = loop {
        if let Some(table_scan) = current.cast::<PhysicalTableScan>() {
            break table_scan;
        }
        if let Some(projection) = current.cast::<PhysicalProjection>() {
            let select_list = projection.select_list();
            partition_columns = partition_columns
                .iter()
                .map(|&column| select_list.get(column as usize).and_then(reference_index))
                .collect::<Option<Vec<_>>>()?;
        } else if current.cast::<PhysicalFilter>().is_none() {
            // Unsupported operator for partition pass-through.
            return None;
        }
        current = current.children().first()?.as_ref();
    };
    (table_scan.partition_info(&mut partition_columns)? == TablePartitionInfo::SingleValuePartitions)
        .then_some(partition_columns)
}

/// The minimum and slot index bits of every group, if a perfect hash aggregate can
/// compute the aggregate (DuckDB's `CanUsePerfectHashAggregate`): every group is an
/// integer whose statistics bound it (small types are bounded by their type), the bits
/// stay within `threshold`, and no aggregate is DISTINCT.
fn perfect_hash_groups(
    groups: &[Expression],
    group_stats: &[Option<roastedduck_storage::statistics::BaseStatistics>],
    aggregates: &[BoundAggregateExpression],
    threshold: u64,
) -> Option<(Vec<Value>, Vec<usize>)> {
    use roastedduck_storage::statistics::BaseStatistics;
    let mut minima = Vec::with_capacity(groups.len());
    let mut required_bits = Vec::with_capacity(groups.len());
    let mut perfect_hash_bits = 0;
    for (index, group) in groups.iter().enumerate() {
        let ty = &group.return_type;
        let physical = ty.physical_type();
        if !matches!(
            physical,
            PhysicalType::Int8
                | PhysicalType::Int16
                | PhysicalType::Int32
                | PhysicalType::Int64
                | PhysicalType::UInt8
                | PhysicalType::UInt16
                | PhysicalType::UInt32
                | PhysicalType::UInt64
        ) {
            return None;
        }
        let stats = if let Some(stats) = group_stats.get(index).cloned().flatten() {
            stats
        } else {
            // Small types are bounded by the type itself.
            if !matches!(
                physical,
                PhysicalType::Int8 | PhysicalType::Int16 | PhysicalType::UInt8 | PhysicalType::UInt16
            ) {
                return None;
            }
            let mut stats = BaseStatistics::create_unknown(ty.clone());
            if let Some(numeric) = stats.numeric_mut() {
                numeric.min = roastedduck_storage::statistics::minimum_value(ty);
                numeric.max = roastedduck_storage::statistics::maximum_value(ty);
            }
            stats
        };
        stats.numeric().filter(|numeric| numeric.has_min_max())?;
        let (min, max) = (stats.numeric_min()?, stats.numeric_max()?);
        // A maximum below the minimum (no rows) fails here too.
        let range = u64::try_from(max.as_i128()? - min.as_i128()?).ok()?;
        // Bail out on any range of 2^31 or more.
        if range >= u64::from(i32::MAX.unsigned_abs()) {
            return None;
        }
        // One more for NULL, one more to count from one (`RequiredBitsForValue`).
        let range = range + 2;
        let bits = range.bit_width() as usize;
        perfect_hash_bits += bits;
        if perfect_hash_bits as u64 > threshold {
            return None;
        }
        minima.push(min);
        required_bits.push(bits);
    }
    if aggregates.iter().any(BoundAggregateExpression::is_distinct) {
        return None;
    }
    Some((minima, required_bits))
}

fn bind_sorted_aggregate(
    mut aggregate: BoundAggregateExpression,
    client: Option<&roastedduck_planner::ClientContext>,
) -> Result<BoundAggregateExpression> {
    let Some(order_bys) = aggregate.order_bys.take() else {
        return Ok(aggregate);
    };
    if aggregate.children.is_empty() {
        return Ok(aggregate);
    }
    // 2.0.1: an exported state is the buffer of values, whose layout was fixed at bind
    // time and is part of its type. Only an aggregate in `STATE_EXPORT` mode exports it:
    // `combine_aggr(s ORDER BY g)` also returns an ordered state type, but it is an
    // ordinary sorted aggregate over the states.
    if aggregate.function.ops.is_state_export()
        && let Some(export_layout) = ordered_export_layout(&aggregate.function.return_type)
    {
        return bind_sorted_export(aggregate, order_bys.orders, &export_layout, client);
    }
    // `BoundOrderModifier::Simplify`: each ordering is only needed once.
    let mut orders: Vec<BoundOrderByNode> = Vec::with_capacity(order_bys.orders.len());
    for order in order_bys.orders {
        if !orders
            .iter()
            .any(|seen| seen.expression.equals(&order.expression))
        {
            orders.push(order);
        }
    }
    let sorted_orders: Vec<SortedOrder> = orders
        .iter()
        .map(|order| SortedOrder {
            ty: order.expression.return_type.clone(),
            modifiers: OrderModifiers::new(
                if order.order_type == OrderType::Descending {
                    SortOrderType::Descending
                } else {
                    SortOrderType::Ascending
                },
                if order.null_order == OrderByNullType::NullsLast {
                    NullOrder::NullsLast
                } else {
                    NullOrder::NullsFirst
                },
            ),
            argument: aggregate
                .children
                .iter()
                .position(|child| child.equals(&order.expression)),
        })
        .collect();
    let argument_types: Vec<_> = aggregate
        .children
        .iter()
        .map(|child| child.return_type.clone())
        .collect();
    let binding = sorted::bind_sorted_aggregate(
        aggregate.function,
        aggregate.bind_info.take(),
        &argument_types,
        &sorted_orders,
    )?;
    if binding.append_orders {
        aggregate
            .children
            .extend(orders.into_iter().map(|order| order.expression));
    }
    aggregate.function = binding.function;
    aggregate.bind_info = Some(binding.bind_data);
    Ok(aggregate)
}

/// The buffer types and ORDER BY keys of an ordered aggregate state.
type OrderedExportLayout = (Vec<LogicalType>, Vec<(usize, OrderModifiers)>);

/// The buffer types and ORDER BY keys of an ordered aggregate's exported state type, if
/// `ty` is one (2.0.1's `ExportAggregateFunction::GetSortedStateOrders`).
fn ordered_export_layout(ty: &LogicalType) -> Option<OrderedExportLayout> {
    if !ty.is_aggregate_state() || ty.id() != roastedduck_types::LogicalTypeId::List {
        return None;
    }
    let orders = ty.extension_info()?.properties.get("order_bys")?;
    let buffer: Vec<LogicalType> = ty
        .child_type()?
        .struct_children()?
        .iter()
        .map(|(_, child)| child.clone())
        .collect();
    let orders = sorted::parse_state_orders(orders, buffer.len()).ok()?;
    Some((buffer, orders))
}

/// `BindSortedAggregate` of an exported ordered aggregate: the arguments and keys are cast
/// to the buffer types fixed at bind time, the keys are not simplified, and the sorted
/// wrapper exports its buffer.
fn bind_sorted_export(
    mut aggregate: BoundAggregateExpression,
    mut orders: Vec<BoundOrderByNode>,
    (buffer, keys): &(Vec<LogicalType>, Vec<(usize, OrderModifiers)>),
    client: Option<&roastedduck_planner::ClientContext>,
) -> Result<BoundAggregateExpression> {
    if keys.len() != orders.len() || aggregate.children.len() > buffer.len() {
        return Err(Error::internal(format!(
            "Exported state layout of ordered aggregate {} does not match its ORDER BY",
            aggregate.function.name
        )));
    }
    // The statistics optimizer may have narrowed the buffered columns since the exported
    // type was fixed (e.g. INTEGER to UTINYINT): cast them back (the widening preserves the
    // sort order).
    let name = Arc::clone(&aggregate.function.name);
    let cast_to = |expression: Expression, ty: &LogicalType| -> Result<Expression> {
        if &expression.return_type == ty {
            return Ok(expression);
        }
        let client = client.ok_or_else(|| {
            Error::internal(format!(
                "Exported state of ordered aggregate {name} buffers {ty}, got {}",
                expression.return_type
            ))
        })?;
        roastedduck_planner::function_binder::add_cast_to_type(client, expression, ty, false)
    };
    aggregate.children = std::mem::take(&mut aggregate.children)
        .into_iter()
        .zip(buffer)
        .map(|(child, ty)| cast_to(child, ty))
        .collect::<Result<_>>()?;
    for (order, &(column, _)) in orders.iter_mut().zip(keys) {
        let expression = std::mem::replace(
            &mut order.expression,
            Expression::constant(Value::null(LogicalType::SQLNULL)),
        );
        order.expression = cast_to(expression, &buffer[column])?;
    }
    let argument_count = aggregate.children.len();
    let sorted_orders: Vec<SortedOrder> = keys
        .iter()
        .map(|&(column, modifiers)| SortedOrder {
            ty: buffer[column].clone(),
            modifiers,
            argument: (column < argument_count).then_some(column),
        })
        .collect();
    let binding = sorted::bind_sorted_aggregate(
        aggregate.function.clone(),
        aggregate.bind_info.take(),
        &buffer[..argument_count],
        &sorted_orders,
    )?;
    if binding.append_orders {
        aggregate
            .children
            .extend(orders.drain(..).map(|order| order.expression));
    }
    let state_type = aggregate.function.return_type.clone();
    aggregate.function =
        roastedduck_function::aggregate::export::set_state_export(&binding.function, state_type);
    aggregate.bind_info = Some(binding.bind_data);
    Ok(aggregate)
}

fn not_implemented(operator_type: LogicalOperatorType) -> Error {
    Error::not_implemented(format!(
        "physical plan for logical operator {}",
        operator_type.name()
    ))
}

/// Evaluates the rows of a `VALUES` list into chunks (DuckDB materialises foldable rows
/// into a `ColumnDataCollection`).
fn evaluate_rows(types: &[LogicalType], rows: &[Vec<Expression>]) -> Result<Vec<DataChunk>> {
    let mut chunks = Vec::new();
    for batch in rows.chunks(STANDARD_VECTOR_SIZE) {
        let mut chunk = DataChunk::with_types(types, batch.len());
        for (row_index, row) in batch.iter().enumerate() {
            for (column, expression) in row.iter().enumerate() {
                let value = ExpressionExecutor::evaluate_scalar(expression)?;
                chunk.column_mut(column).set_value(row_index, &value)?;
            }
        }
        chunk.set_len(batch.len());
        chunks.push(chunk);
    }
    Ok(chunks)
}

/// Whether a LIMIT over `child` collects its rows in parallel by batch (`UseBatchLimit`):
/// only over a filter or a join, since over a plain table scan the threads would scan many
/// rows just to throw them away, and only for a constant limit (plus offset) of at most
/// [`BATCH_LIMIT_THRESHOLD`] rows, which every thread may keep.
fn use_batch_limit(child: &dyn PhysicalOperator, limit: &BoundLimitNode, offset: &BoundLimitNode) -> bool {
    let mut current = child;
    loop {
        match current.name() {
            "TABLE_SCAN" if current.table_filters().is_none() => return false,
            "PROJECTION" => match current.children().first() {
                Some(next) => current = next.as_ref(),
                None => break,
            },
            _ => break,
        }
    }
    let BoundLimitNode::ConstantValue(limit) = limit else {
        return false;
    };
    let total = match offset {
        BoundLimitNode::ExpressionValue(_) => return false,
        BoundLimitNode::ConstantValue(offset) => limit.saturating_add(*offset),
        _ => *limit,
    };
    total <= BATCH_LIMIT_THRESHOLD
}

/// `PhysicalPlanGenerator::CreatePlan(LogicalCopyToFile &)`.
fn plan_copy_to_file(
    copy: roastedduck_planner::operator::LogicalCopyToFile,
    child: PhysicalRef,
    context: Option<&PlanContext>,
) -> Result<PhysicalRef> {
    let (threads, preserve_setting) = context.map_or((1, true), |context| {
        (context.threads, context.preserve_insertion_order)
    });
    let setting_u64 = |name: &str, default: u64| {
        context
            .and_then(|context| context.client.function_client.settings())
            .and_then(|settings| settings.current_setting(name).ok())
            .and_then(|value| value.as_u64())
            .unwrap_or(default)
    };
    let mut preserve_insertion_order =
        order_preservation::preserve_insertion_order(child.as_ref(), preserve_setting);
    let mut supports_batch_index = order_preservation::use_batch_index(child.as_ref(), threads);
    if let Some(preserve) = copy.preserve_order {
        preserve_insertion_order = preserve;
    }
    if copy.per_thread_output
        || copy.partition_output
        || !copy.partition_columns.is_empty()
        || !copy.order_columns.is_empty()
    {
        if copy.preserve_order == Some(true) {
            return Err(Error::invalid_input(
                "PRESERVE_ORDER is not supported with these parameters",
            ));
        }
        // Hive partitioning and per-thread output do not keep the insertion order and do not
        // support batch indexes.
        preserve_insertion_order = false;
        supports_batch_index = false;
    } else if copy.file_size_bytes.is_some() || copy.rotate {
        // Rotated files are written one after another, so a required order is kept across
        // them: by the batch writer, or by sinking sequentially. An unordered source's
        // insertion order still writes in parallel.
        if copy.preserve_order.is_none() {
            preserve_insertion_order = order_preservation::order_preservation_recursive(child.as_ref())
                == crate::operator::OrderPreservationType::FixedOrder;
        }
        if copy.use_tmp_file || copy.function.copy_to_file_size.is_none() {
            supports_batch_index = false;
        }
    }
    let mode = copy.function.execution_mode.as_ref().map_or(
        roastedduck_function::copy::CopyFunctionExecutionMode::RegularCopyToFile,
        |mode| {
            mode(
                copy.bind_data.as_ref(),
                preserve_insertion_order,
                supports_batch_index,
            )
        },
    );
    let batch = mode == roastedduck_function::copy::CopyFunctionExecutionMode::BatchCopyToFile;
    if batch && !supports_batch_index {
        return Err(Error::internal(
            "BATCH_COPY_TO_FILE can only be used if batch indexes are supported",
        ));
    }
    let mut file_path = copy.file_path;
    // The writers open the file on worker threads, where the statement's file opener is
    // not set, so the access configuration is checked here (`OpenerFileSystem`).
    roastedduck_function::file_system::verify_can_access_file(&file_path)?;
    file_path = roastedduck_function::file_system::expand_path_bytes(&file_path);
    if copy.use_tmp_file {
        file_path = match file_path.iter().rposition(|byte| *byte == b'/') {
            Some(slash) => {
                roastedduck_common::byte_format!("{}tmp_{}", &file_path[..=slash], &file_path[slash + 1..])
            }
            None => roastedduck_common::byte_format!("tmp_{file_path}"),
        };
    }
    let order_columns = copy
        .order_columns
        .into_iter()
        .map(|order| crate::operators::CopyOrderColumn {
            expression: order.expression,
            descending: order.order_type == roastedduck_ast::OrderType::Descending,
            nulls_first: order.null_order == roastedduck_ast::OrderByNullType::NullsFirst,
        })
        .collect();
    let options = crate::operators::CopyToFileOptions {
        file_path,
        use_tmp_file: copy.use_tmp_file,
        overwrite_mode: copy.overwrite_mode,
        filename_pattern: copy.filename_pattern,
        file_extension: copy.file_extension,
        per_thread_output: copy.per_thread_output,
        file_size_bytes: copy.file_size_bytes,
        batch_size: copy.batch_size,
        batch_size_bytes: copy.batch_size_bytes,
        batches_per_file: copy.batches_per_file,
        rotate: copy.rotate,
        partition_output: copy.partition_output,
        partition_columns: copy.partition_columns,
        order_columns,
        partition_path: copy.partition_path_expression,
        write_partition_columns: copy.write_partition_columns,
        write_empty_file: copy.write_empty_file,
        hive_file_pattern: copy.hive_file_pattern,
        return_type: copy.return_type,
        query_names: copy.query_names,
        query_types: copy.query_types,
        names: copy.names,
        expected_types: copy.expected_types,
        partitioned_write_flush_threshold: setting_u64("partitioned_write_flush_threshold", 524_288),
        partitioned_write_max_open_files: setting_u64("partitioned_write_max_open_files", 100),
    };
    let parallel = mode == roastedduck_function::copy::CopyFunctionExecutionMode::ParallelCopyToFile
        && !options.partition_output;
    let operator = crate::operators::PhysicalCopyToFile::new(child, copy.function, copy.bind_data, options);
    Ok(Arc::new(if batch {
        operator.with_batches()
    } else if parallel {
        operator.with_parallel_writes()
    } else {
        operator
    }))
}

/// Computes the defaults of the columns an INSERT leaves out
/// (`PhysicalPlanGenerator::ResolveDefaultsProjection`).
fn resolve_defaults(insert: &LogicalInsert, child: PhysicalRef) -> Result<PhysicalRef> {
    if insert.column_index_map.is_empty() {
        return Ok(child);
    }
    let input_types = child.types().to_vec();
    let expressions = insert
        .column_index_map
        .iter()
        .enumerate()
        .map(|(column, source)| match source {
            Some(source) => input_types
                .get(*source)
                .map(|ty| Expression::reference("", ty.clone(), *source as u64))
                .ok_or_else(|| Error::internal("insert column map out of range")),
            None => insert
                .bound_defaults
                .get(column)
                .cloned()
                .ok_or_else(|| Error::internal("insert without a default")),
        })
        .collect::<Result<Vec<_>>>()?;
    let types = expressions.iter().map(|e| e.return_type.clone()).collect();
    Ok(Arc::new(PhysicalProjection::new(types, expressions, child)))
}

/// Prepares the scans of a server for a statement that writes to one, and counts them.
fn prepare_remote_modify(plan: &mut LogicalOperator) -> Result<usize> {
    let mut scans = 0;
    if let LogicalKind::Get(get) = &mut plan.kind
        && let Some(callback) = &get.function.prepare_modify
        && let Some(data) = &get.bind_data
    {
        get.bind_data = Some(callback(data.as_ref())?);
        scans += 1;
    }
    for child in &mut plan.children {
        scans += prepare_remote_modify(child)?;
    }
    Ok(scans)
}

/// The change of a table that a server owns.
fn remote_modify(
    context: &PlanContext,
    rows: PhysicalRef,
    table: &CatalogEntry,
    target: RemoteModifyTarget,
    buffered: bool,
) -> Result<PhysicalRef> {
    let operator = crate::operators::PhysicalRemoteModify::new(
        rows,
        table,
        target,
        context.transaction.clone(),
        context.client.function_client.clone(),
    )?;
    Ok(Arc::new(operator.with_buffered_input(buffered)))
}

/// Casts rows to the types in which the server of `catalog` stores them.
fn cast_to_stored_types(context: &PlanContext, catalog: &Catalog, rows: PhysicalRef) -> Result<PhysicalRef> {
    let backend = catalog
        .backend()
        .ok_or_else(|| Error::internal("a table of a server in a catalog without one"))?;
    let stored: Vec<_> = rows.types().iter().map(|ty| backend.stored_type(ty)).collect();
    if stored == rows.types() {
        return Ok(rows);
    }
    let expressions = rows
        .types()
        .iter()
        .zip(&stored)
        .enumerate()
        .map(|(column, (ty, stored))| {
            let value = Expression::reference("", ty.clone(), column as u64);
            roastedduck_planner::function_binder::add_cast_to_type(&context.client, value, stored, false)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Arc::new(PhysicalProjection::new(stored, expressions, rows)))
}

/// The table a `CREATE TABLE` creates.
fn created_table(info: &roastedduck_ast::CreateInfo) -> Result<&roastedduck_ast::CreateTableInfo> {
    match &info.kind {
        roastedduck_ast::CreateInfoKind::Table(table) => Ok(table),
        _ => Err(Error::internal("expected a table")),
    }
}

/// The operator of another system for an INSERT of `rows`.
fn remote_insert(
    context: &PlanContext,
    plan: Box<dyn std::any::Any + Send + Sync>,
    rows: PhysicalRef,
) -> Result<PhysicalRef> {
    let plan = plan
        .downcast::<crate::operators::RemoteInsertPlan>()
        .map_err(|_| Error::internal("a catalog with an unknown plan for INSERT"))?;
    Ok((plan.0)(crate::operators::RemoteInsertInput {
        order: crate::operators::SinkOrder::of(
            rows.as_ref(),
            context.threads,
            context.preserve_insertion_order,
        ),
        rows,
        client: Arc::clone(&context.client.function_client),
        transaction: Arc::clone(&context.transaction),
    }))
}

/// Whether a table has a foreign key to itself.
fn refers_to_itself(constraints: &TableConstraints, table: &Arc<DataTable>) -> bool {
    constraints
        .foreign_keys
        .iter()
        .any(|foreign_key| Arc::ptr_eq(&foreign_key.other, table))
}

/// The insert DuckDB plans for `child` (`DuckCatalog::PlanInsert`, `PlanCreateTableAs`): a
/// batch insert when the order must be kept and every source numbers its batches, a
/// parallel insert when the order does not matter (and there are several threads), a
/// serial one otherwise. `parallel_ok` is false for `RETURNING` and, unlike DuckDB, for a
/// table with a foreign key to itself: its rows may refer to rows inserted before them,
/// which threads do not see until the insert finishes.
fn insert_operator(
    context: &PlanContext,
    child: PhysicalRef,
    target: InsertTarget,
    constraints: TableConstraints,
    return_chunk: bool,
    parallel_ok: bool,
) -> PhysicalRef {
    let transaction = Arc::clone(&context.transaction);
    let parallel_streaming =
        !order_preservation::preserve_insertion_order(child.as_ref(), context.preserve_insertion_order);
    if parallel_ok
        && !parallel_streaming
        && order_preservation::use_batch_index(child.as_ref(), context.threads)
    {
        return Arc::new(PhysicalBatchInsert::new(child, target, transaction, constraints));
    }
    Arc::new(
        PhysicalInsert::new(child, target, transaction, constraints, return_chunk)
            .with_parallel(parallel_ok && parallel_streaming && context.threads > 1),
    )
}

/// `TryCreateLimitedDistinct` looks through at most one projection.
/// Keep regular aggregation for payloads, grouping sets, dynamic limits
/// and large hash tables whose worker-local combines would be expensive.
fn limited_distinct(
    child: &PhysicalRef,
    limit: &BoundLimitNode,
    offset: &BoundLimitNode,
) -> Option<PhysicalRef> {
    const THRESHOLD: u64 = 100_000;
    let BoundLimitNode::ConstantValue(limit) = limit else {
        return None;
    };
    let total = match offset {
        BoundLimitNode::Unset => *limit,
        BoundLimitNode::ConstantValue(offset) => limit.checked_add(*offset)?,
        _ => return None,
    };
    if total > THRESHOLD {
        return None;
    }
    let aggregate = |plan: &PhysicalRef| -> Option<PhysicalRef> {
        let operator = if let Some(hash) = plan.cast::<PhysicalHashAggregate>() {
            hash.limited(total as usize)?
        } else {
            plan.cast::<PhysicalPerfectHashAggregate>()?
                .limited(total as usize)?
        };
        Some(Arc::new(operator))
    };
    if let Some(projection) = child.cast::<PhysicalProjection>() {
        let input = aggregate(projection.children().first()?)?;
        return Some(Arc::new(PhysicalProjection::new(
            child.types().to_vec(),
            projection.select_list().to_vec(),
            input,
        )));
    }
    aggregate(child)
}
