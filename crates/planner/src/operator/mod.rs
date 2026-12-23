//! Logical operators (DuckDB's `LogicalOperator` hierarchy in `planner/operator`).
//!
//! A [`LogicalOperator`] holds the members every operator has (children, expressions,
//! output types, cardinality estimate) and its operator-specific data in [`LogicalKind`].
//! The generic members let plan rewrites traverse any operator uniformly.

mod cardinality;
mod copy_to_file;
pub(crate) use copy_to_file::random_uuid;
mod debug_plan;
mod display;
mod explain;
mod expression_filter;
mod serialize;
mod table_index;

use std::sync::{Arc, Mutex, PoisonError};

use roastedduck_ast::{
    CteMaterialize, ExplainFormat, ExplainType, ExpressionType, JoinType, SampleOptions, SetScope,
    TransactionInfo,
};
use roastedduck_common::{Error, Result};
use roastedduck_function::{FunctionData, TableFunction};
use roastedduck_types::{LogicalType, SharedChunks, Value};

use crate::binder::CorrelatedColumns;
use crate::column_binding::generate_column_bindings;
use crate::expression::{BoundOrderByNode, BoundOrderModifier, Expression, ExpressionKind};
use crate::generated::enums::{DistinctType, LogicalOperatorType, TupleDataValidityType};
use crate::prepared::PreparedStatementData;
use crate::ColumnBinding;

pub use copy_to_file::{
    CopyFunctionReturnType, CopyOverwriteMode, ExportedTable, FileNameSegment, FilenamePattern,
    LogicalCopyToFile, LogicalExport,
};
pub use debug_plan::{debug_plan, debug_plan_enabled};
pub use display::render_plan;
pub use explain::{logical_operator_name, renderer_kind};
pub use expression_filter::{ExpressionTableFilter, table_filter_is_not_null, table_filter_rejects_null};

/// A LIMIT or OFFSET value (DuckDB's `BoundLimitNode`).
#[derive(Clone, Debug, Default)]
pub enum BoundLimitNode {
    #[default]
    Unset,
    /// `LIMIT 10`
    ConstantValue(u64),
    /// `LIMIT 10%`
    ConstantPercentage(f64),
    /// `LIMIT (expr)`
    ExpressionValue(Box<Expression>),
    /// `LIMIT (expr)%`
    ExpressionPercentage(Box<Expression>),
}

impl BoundLimitNode {
    /// The expression of a non-constant limit.
    pub fn expression_mut(&mut self) -> Option<&mut Expression> {
        match self {
            Self::ExpressionValue(expression) | Self::ExpressionPercentage(expression) => Some(expression),
            Self::Unset | Self::ConstantValue(_) | Self::ConstantPercentage(_) => None,
        }
    }

    /// The expression of a non-constant limit.
    pub fn expression(&self) -> Option<&Expression> {
        match self {
            Self::ExpressionValue(expression) | Self::ExpressionPercentage(expression) => Some(expression),
            Self::Unset | Self::ConstantValue(_) | Self::ConstantPercentage(_) => None,
        }
    }
}

/// A set of group indexes (DuckDB's `GroupingSet`).
pub type GroupingSet = std::collections::BTreeSet<u64>;

pub use roastedduck_types::{ColumnIndex, ColumnIndexType};

/// The pseudo column id of `rowid` (DuckDB's `COLUMN_IDENTIFIER_ROW_ID`).
pub const COLUMN_IDENTIFIER_ROW_ID: u64 = u64::MAX;

/// The pseudo column id of a scan that needs no column (DuckDB's
/// `COLUMN_IDENTIFIER_EMPTY`).
pub const COLUMN_IDENTIFIER_EMPTY: u64 = u64::MAX - 1;

/// `GROUP BY` aggregation (DuckDB's `LogicalAggregate`). The aggregates are the
/// operator's `expressions`.
#[derive(Clone, Debug, Default)]
pub struct LogicalAggregate {
    pub group_index: u64,
    pub aggregate_index: u64,
    pub groupings_index: u64,
    pub groups: Vec<Expression>,
    pub grouping_sets: Vec<GroupingSet>,
    /// For each `GROUPING(...)` call: the group indexes it inspects.
    pub grouping_functions: Vec<Vec<u64>>,
    /// The statistics of each group, set by statistics propagation (DuckDB's
    /// `group_stats`); they decide on perfect hash aggregation.
    pub group_stats: Vec<Option<roastedduck_storage::statistics::BaseStatistics>>,
    /// Whether the inputs of the aggregates can be NULL, set by statistics propagation.
    pub distinct_validity: TupleDataValidityType,
}

/// A table or table function scan (DuckDB's `LogicalGet`).
#[derive(Clone, Debug)]
pub struct LogicalGet {
    pub table_index: u64,
    pub function: TableFunction,
    pub bind_data: Option<Arc<dyn FunctionData>>,
    /// The function was bound from an object of this process that a client attached to the call
    /// (DuckDB's `LogicalGet::bind_info`), so the scan can neither be written nor repeated.
    pub process_local: bool,
    /// All columns the function can produce.
    pub returned_types: Vec<LogicalType>,
    pub names: Vec<roastedduck_common::ByteString>,
    /// The columns actually scanned (indexes into `returned_types`).
    pub column_ids: Vec<ColumnIndex>,
    /// The scanned columns that are output (empty: all of them).
    pub projection_ids: Vec<u64>,
    pub parameters: Vec<Value>,
    pub named_parameters: Vec<(roastedduck_common::ByteString, Value)>,
    pub input_table_types: Vec<LogicalType>,
    pub input_table_names: Vec<roastedduck_common::ByteString>,
    /// Input columns of a table-in/table-out function passed through to the output.
    pub projected_input: Vec<u64>,
    /// The column holding `WITH ORDINALITY` numbers.
    pub ordinality_index: Option<u64>,
    /// The columns bound so far through the scan's table binding, which shares them
    /// (DuckDB's `TableBinding` refers to the scan's `column_ids`).
    pub shared_column_ids: Option<SharedColumnIds>,
    /// The current transaction for native row estimates. A cached plan
    /// must not keep a completed transaction or its local storage alive.
    pub scan_transaction: std::sync::Weak<roastedduck_storage::Transaction>,
    /// The scanned table of a base table scan (DuckDB's `LogicalGet::GetTable`).
    pub table: Option<Arc<roastedduck_catalog::CatalogEntry>>,
    /// The catalog and schema of the scanned table, for `EXPLAIN`.
    pub table_schema: Option<(roastedduck_common::ByteString, roastedduck_ast::SchemaKey)>,
    /// Filters pushed into the scan, keyed by the filtered column's index in
    /// `column_ids` (DuckDB's `LogicalGet::table_filters`).
    pub table_filters: roastedduck_storage::TableFilterSet,
    /// Filters that joins above set at run time, keyed by position in `column_ids`
    /// (DuckDB's `LogicalGet::dynamic_filters`).
    pub dynamic_filters: Option<Arc<roastedduck_storage::table_filter::DynamicTableFilterSet>>,
    /// SYSTEM sampling pushed into the scan (DuckDB's `extra_info.sample_options`).
    pub sample_options: Option<Box<roastedduck_ast::SampleOptions>>,
    /// The filters that pruned the scanned files, for `EXPLAIN` (the rest of DuckDB's
    /// `ExtraOperatorInfo`).
    pub file_filters: FileFilterInfo,
    /// The order a table scan reads its row groups in (DuckDB's
    /// `row_group_order_options`, set by the `RowGroupPruner`).
    pub row_group_order: Option<roastedduck_storage::table::RowGroupOrderOptions>,
    /// The table scan feeds a `CREATE INDEX` (`TableScanBindData::is_create_index`).
    pub is_create_index: bool,
}

/// The file filters of a scan (DuckDB's `ExtraOperatorInfo::file_filters`, `total_files`
/// and `filtered_files`).
#[derive(Clone, Debug, Default)]
pub struct FileFilterInfo {
    /// Complete predicates removed from the plan after file pruning. Column
    /// indices refer to the original source, before projection pushdown.
    pub expressions: Option<Vec<Expression>>,
    /// The filters that pruned a file, concatenated.
    pub filters: String,
    pub total_files: Option<u64>,
    pub filtered_files: Option<u64>,
}

impl FileFilterInfo {
    pub const TABLE_INDEX: u64 = u64::MAX - 1;

    /// The `EXPLAIN` entries: `File Filters` and `Scanning Files`.
    pub fn explain_params(&self) -> Vec<(String, String)> {
        if self.filters.is_empty() {
            return Vec::new();
        }
        let mut result = vec![("File Filters".to_owned(), self.filters.clone())];
        if let (Some(filtered), Some(total)) = (self.filtered_files, self.total_files) {
            result.push(("Scanning Files".to_owned(), format!("{filtered}/{total}")));
        }
        result
    }
}

/// The output bindings of INSERT/DELETE/UPDATE: the table's columns with `RETURNING`, the
/// row count otherwise.
fn modify_bindings(
    return_chunk: bool,
    table_index: u64,
    table: &roastedduck_catalog::CatalogEntry,
) -> Vec<ColumnBinding> {
    if return_chunk {
        generate_column_bindings(table_index, table_types(table).len())
    } else {
        // 2.0.1: the count column is the statement's own binding, so that two statements
        // in one plan (row trigger bodies) never share it.
        vec![ColumnBinding::new(table_index, 0)]
    }
}

/// Splits AND-ed predicates into separate expressions (DuckDB's
/// `LogicalFilter::SplitPredicates`): further children go to the end of the list.
pub fn split_predicates(expressions: &mut Vec<Expression>) -> bool {
    let mut found = false;
    let mut i = 0;
    while i < expressions.len() {
        if expressions[i].expression_type == ExpressionType::ConjunctionAnd
            && let ExpressionKind::Conjunction(conjunction) = &mut expressions[i].kind
            && !conjunction.children.is_empty()
        {
            found = true;
            let mut children = std::mem::take(&mut conjunction.children).into_iter();
            let first = children.next();
            expressions.extend(children);
            if let Some(first) = first {
                expressions[i] = first;
            }
            // Check the replacement again: it may be an AND too.
            continue;
        }
        i += 1;
    }
    found
}

/// The column ids of a scan, shared between its table binding and the scan.
pub type SharedColumnIds = Arc<Mutex<Vec<ColumnIndex>>>;

/// Copies the columns bound through table bindings into the scans of `op`'s tree.
pub fn sync_column_ids(op: &mut LogicalOperator) {
    if let LogicalKind::Get(get) = &mut op.kind {
        get.sync_column_ids();
    }
    for child in &mut op.children {
        sync_column_ids(child);
    }
}

impl LogicalGet {
    /// Native storage capabilities must not be inferred merely from table identity.
    pub fn is_native_table(&self) -> bool {
        self.table.as_ref().is_some_and(|entry| matches!(&entry.kind, roastedduck_catalog::EntryKind::Table(table) if table.backend.is_none()))
    }
    /// Takes over the columns bound through the table binding so far.
    pub fn sync_column_ids(&mut self) {
        if let Some(shared) = &self.shared_column_ids {
            self.column_ids
                .clone_from(&shared.lock().unwrap_or_else(PoisonError::into_inner));
        }
    }

    /// The type of a scanned column.
    pub fn column_type(&self, column: &ColumnIndex) -> LogicalType {
        if column.is_row_id_column()
            || (column.index == roastedduck_storage::COLUMN_IDENTIFIER_ROW_NUMBER && self.is_native_table())
        {
            return LogicalType::BIGINT;
        }
        if column.index == COLUMN_IDENTIFIER_EMPTY {
            return LogicalType::BOOLEAN;
        }
        if column.has_type() {
            // A pushed-down extract produces the extracted field (`GetScanType`).
            return column.scan_type().clone();
        }
        if let Some(ty) = self.returned_types.get(column.index as usize) {
            return ty.clone();
        }
        self.virtual_column(column.index)
            .map_or(LogicalType::BIGINT, |(_, ty)| ty)
    }

    /// The name of a scanned column, virtual columns included.
    pub fn column_name(&self, column: &ColumnIndex) -> roastedduck_common::ByteString {
        if column.index == roastedduck_storage::COLUMN_IDENTIFIER_ROW_NUMBER && self.is_native_table() {
            return "row_number".into();
        }
        if let Some(name) = self.names.get(column.index as usize) {
            return name.clone();
        }
        self.virtual_column(column.index)
            .map(|(name, _)| name)
            .unwrap_or_default()
    }

    /// The name and type of the function's virtual column `index` (`GetVirtualColumns`).
    pub fn virtual_column(&self, index: u64) -> Option<(roastedduck_common::ByteString, LogicalType)> {
        let virtual_columns = self.function.get_virtual_columns.as_ref()?;
        virtual_columns(self.bind_data.as_deref())
            .into_iter()
            .find(|(id, _, _)| *id == index)
            .map(|(_, name, ty)| (name, ty))
    }
}

/// A join on comparisons between the two sides (DuckDB's `JoinCondition`).
#[derive(Clone, Debug)]
pub struct JoinCondition {
    pub left: Expression,
    pub right: Expression,
    pub comparison: ExpressionType,
}

/// Equi/range joins, also the delim and as-of joins (DuckDB's `LogicalComparisonJoin`).
#[derive(Clone, Debug)]
pub struct LogicalComparisonJoin {
    /// `LOGICAL_COMPARISON_JOIN`, `LOGICAL_DELIM_JOIN` or `LOGICAL_ASOF_JOIN`.
    pub operator_type: LogicalOperatorType,
    pub join_type: JoinType,
    /// The table index of the boolean column of a MARK join.
    pub mark_index: u64,
    pub left_projection_map: Vec<u64>,
    pub right_projection_map: Vec<u64>,
    pub conditions: Vec<JoinCondition>,
    pub mark_types: Vec<LogicalType>,
    /// Delim joins: the columns whose distinct values are passed to the right side.
    pub duplicate_eliminated_columns: Vec<Expression>,
    pub delim_flipped: bool,
    /// Extra non-comparison predicate.
    pub predicate: Option<Expression>,
    /// Whether filter pushdown may turn this MARK join into a SEMI or ANTI join (cleared
    /// when the marker is used above the join).
    pub convert_mark_to_semi: bool,
    /// The run-time filters this join sets on the scans of its probe side from the range
    /// of its build keys (DuckDB's `LogicalComparisonJoin::filter_pushdown`).
    pub join_filters: Vec<JoinFilter>,
}

/// The run-time filters of one join condition (DuckDB's `JoinFilterPushdownInfo` for a
/// condition): filters on the probe keys derived from the build keys, set on each target
/// scan.
#[derive(Clone, Debug)]
pub struct JoinFilter {
    /// The condition, by position after equalities were moved first.
    pub condition: usize,
    pub targets: Vec<JoinFilterTarget>,
    /// Whether the build side filters its input, so a bloom filter of its keys is likely
    /// selective (`build_side_has_filter`).
    pub build_side_has_filter: bool,
}

/// One step from the stored column to a join key. These casts run
/// before the original join expression and cannot mask a later error.
#[derive(Clone, Debug)]
pub struct RuntimeFilterCast {
    pub target: LogicalType,
    pub function: roastedduck_function::cast::BoundCastInfo,
    pub try_cast: bool,
    pub can_fail: bool,
}

/// One scan column receiving a join filter (DuckDB's `JoinFilterPushdownFilter` with its
/// `JoinFilterPushdownColumn` for the condition).
#[derive(Clone, Debug)]
pub struct JoinFilterTarget {
    /// Steps in evaluation order. None denotes storage-only pushdown.
    pub casts: Option<Vec<RuntimeFilterCast>>,
    pub null_safe: bool,
    /// The scan's run-time filters.
    pub dynamic_filters: Arc<roastedduck_storage::table_filter::DynamicTableFilterSet>,
    /// The filtered column, by position in the scan's `column_ids`.
    pub column_index: usize,
    /// The scanned column's type, which the build key values are cast to.
    pub storage_type: LogicalType,
    /// The scan's estimated cardinality, 0 if unknown (`estimated_scan_cardinality`).
    pub estimated_scan_cardinality: u64,
}

impl JoinCondition {
    /// The condition as a comparison (DuckDB's `JoinCondition::CreateExpression`).
    pub fn into_expression(self) -> Expression {
        Expression::comparison(self.comparison, self.left, self.right)
    }
}

impl LogicalComparisonJoin {
    /// An explicit MARK can reconstruct a correlated quantifier when its
    /// leading conditions identify groups and the final one compares values.
    /// Keep the group types so empty groups and NULLs are local to each probe.
    pub(crate) fn mark_group_types(&self) -> Option<Vec<LogicalType>> {
        use roastedduck_types::LogicalTypeId as L;
        if self.join_type != JoinType::Mark || self.predicate.is_some() {
            return None;
        }
        let (value, groups) = self.conditions.split_last()?;
        if groups.is_empty()
            || !groups.iter().all(|condition| {
                condition.comparison == ExpressionType::CompareNotDistinctFrom
                    && condition
                        .left
                        .return_type
                        .equals_including_collation(&condition.right.return_type)
            })
        {
            return None;
        }
        let ty = &value.left.return_type;
        if ty != &value.right.return_type || ty.id() == L::Union {
            return None;
        }
        match value.comparison {
            ExpressionType::CompareEqual => {}
            ExpressionType::CompareNotequal if ty.id() != L::Tuple => {}
            ExpressionType::CompareLessthan
            | ExpressionType::CompareLessthanorequalto
            | ExpressionType::CompareGreaterthan
            | ExpressionType::CompareGreaterthanorequalto
                if !ty.is_nested() => {}
            _ => return None,
        }
        Some(
            groups
                .iter()
                .map(|condition| condition.left.return_type.clone())
                .collect(),
        )
    }

    /// Single comparisons, row equality and NULL-safe conjunctions with
    /// a hash key can be evaluated without reconstructing group metadata.
    pub(crate) fn supports_plain_mark(&self) -> bool {
        if self.predicate.is_some() || self.conditions.is_empty() {
            return false;
        }
        let is = |op| self.conditions.iter().any(|c| c.comparison == op);
        self.conditions.len() == 1
            || self
                .conditions
                .iter()
                .all(|c| c.comparison == ExpressionType::CompareEqual)
            || (is(ExpressionType::CompareNotDistinctFrom)
                && self.conditions.iter().all(|c| {
                    matches!(
                        c.comparison,
                        ExpressionType::CompareNotDistinctFrom | ExpressionType::CompareDistinctFrom
                    )
                }))
    }

    /// A join without conditions (DuckDB's `LogicalComparisonJoin(type, logical_type)`).
    pub fn new(join_type: JoinType, operator_type: LogicalOperatorType) -> Self {
        Self {
            operator_type,
            join_type,
            mark_index: 0,
            left_projection_map: Vec::new(),
            right_projection_map: Vec::new(),
            conditions: Vec::new(),
            mark_types: Vec::new(),
            duplicate_eliminated_columns: Vec::new(),
            delim_flipped: false,
            predicate: None,
            convert_mark_to_semi: true,
            join_filters: Vec::new(),
        }
    }
}

impl LogicalDependentJoin {
    /// DuckDB's `LogicalDependentJoin(JoinType)`.
    pub fn new(join_type: JoinType) -> Self {
        Self {
            join: LogicalComparisonJoin::new(join_type, LogicalOperatorType::LogicalDependentJoin),
            condition: None,
            correlated_columns: CorrelatedColumns::default(),
            perform_delim: true,
            any_join: false,
            propagate_null_values: true,
        }
    }
}

/// A dependent (correlated) join to be decorrelated (DuckDB 2.0.1's `LogicalDependentJoin`,
/// a `LogicalJoin`: `join` holds the members it inherits, its join type, mark index and
/// projection maps; its conditions stay empty).
// Mirrors DuckDB's `LogicalDependentJoin` field for field, flags included.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug)]
pub struct LogicalDependentJoin {
    pub join: LogicalComparisonJoin,
    /// The condition of the dependent join, if any.
    pub condition: Option<Expression>,
    /// The columns of the left side the right side references.
    pub correlated_columns: CorrelatedColumns,
    pub perform_delim: bool,
    pub any_join: bool,
    pub propagate_null_values: bool,
}

/// The bound payload of `CREATE / REGISTER / DESTROY EXTERNAL RESOURCE` (DuckDB 2.0.1's
/// `BoundExternalResource`).
#[derive(Clone, Debug, PartialEq)]
pub struct BoundExternalResource {
    pub operation: roastedduck_ast::ExternalResourceOperation,
    /// The resource type (provider); set for CREATE and REGISTER.
    pub type_name: String,
    /// The local name: the `AS <name>` alias (CREATE/REGISTER) or the target (DESTROY).
    pub name: roastedduck_common::ByteString,
    /// The create params, in the iteration order of DuckDB's `unordered_map<string, Value>`.
    pub params: roastedduck_common::OrderedMap<roastedduck_common::ByteString, Value>,
    /// The handle; set for REGISTER.
    pub handle: Value,
}

impl roastedduck_serde::SerializeObject for BoundExternalResource {
    /// `BoundExternalResource::Serialize`.
    fn serialize_fields(&self, serializer: &mut dyn roastedduck_serde::Serializer) -> Result<()> {
        serializer.write_property(100, "operation", &self.operation)?;
        serializer.write_property_with_default(101, "type", &self.type_name)?;
        serializer.write_property_with_default(102, "name", &self.name)?;
        serializer.write_property_with_default(103, "params", &self.params)?;
        serializer.write_property(104, "handle", &self.handle)
    }
}

impl roastedduck_serde::DeserializeObject for BoundExternalResource {
    /// `BoundExternalResource::Deserialize`.
    fn deserialize_fields(deserializer: &mut dyn roastedduck_serde::Deserializer) -> Result<Self> {
        Ok(Self {
            operation: deserializer.read_property(100, "operation")?,
            type_name: deserializer.read_property_with_default(101, "type")?,
            name: deserializer.read_property_with_default(102, "name")?,
            params: deserializer.read_property_with_default(103, "params")?,
            handle: deserializer.read_property(104, "handle")?,
        })
    }
}

roastedduck_serde::impl_object_serde!(BoundExternalResource);

/// Operator-specific data of a logical operator.
#[derive(Clone, Debug)]
pub enum LogicalKind {
    /// Computes `expressions` for each input row.
    Projection {
        table_index: u64,
    },
    /// Keeps rows where all `expressions` are true.
    Filter {
        projection_map: Vec<u64>,
    },
    Aggregate(Box<LogicalAggregate>),
    /// Window functions (`expressions`) computed over the input.
    Window {
        window_index: u64,
    },
    /// `UNNEST` of list `expressions`.
    Unnest {
        unnest_index: u64,
    },
    Limit {
        limit: BoundLimitNode,
        offset: BoundLimitNode,
        /// The constant offset of the query, if the `RowGroupPruner` lowered `offset` by the
        /// rows of the row groups the scan leaves out (DuckDB's `LogicalLimit::unpruned_offset`).
        unpruned_offset: Option<u64>,
    },
    Order {
        orders: Vec<BoundOrderByNode>,
        projection_map: Vec<u64>,
    },
    TopN {
        orders: Vec<BoundOrderByNode>,
        limit: u64,
        offset: u64,
        /// As in [`LogicalKind::Limit`].
        unpruned_offset: Option<u64>,
        /// The run-time filter on the first ORDER BY column pushed into scans, which
        /// the Top-N tightens as its heap fills (DuckDB's `LogicalTopN::dynamic_filter`).
        dynamic_filter: Option<Arc<roastedduck_storage::table_filter::DynamicFilterData>>,
    },
    Distinct {
        distinct_type: DistinctType,
        distinct_targets: Vec<Expression>,
        order_by: Option<BoundOrderModifier>,
    },
    Sample {
        sample_options: Box<SampleOptions>,
    },
    Pivot {
        pivot_index: u64,
        bound_pivot: Box<BoundPivotInfo>,
    },
    Get(Box<LogicalGet>),
    /// Scans materialised data (DuckDB's `LogicalColumnDataGet`).
    ChunkGet {
        table_index: u64,
        /// Physical types of the shared materialized collection.
        chunk_types: Vec<LogicalType>,
        /// Output position to underlying column. An empty list scans only row counts.
        column_ids: Vec<u64>,
        collection: SharedChunks,
    },
    /// The duplicate-eliminated input of a delim join.
    DelimGet {
        table_index: u64,
        chunk_types: Vec<LogicalType>,
    },
    /// Rows of expressions (`VALUES`), evaluated against a child row.
    ExpressionGet {
        table_index: u64,
        expr_types: Vec<LogicalType>,
        expressions: Vec<Vec<Expression>>,
    },
    /// A single row with no columns (`SELECT 42`).
    DummyScan {
        table_index: u64,
    },
    /// No rows at all.
    EmptyResult {
        return_types: Vec<LogicalType>,
        bindings: Vec<ColumnBinding>,
    },
    /// A reference to a CTE's result.
    CteRef {
        table_index: u64,
        cte_index: u64,
        chunk_types: Vec<LogicalType>,
        bound_columns: Vec<roastedduck_common::ByteString>,
        correlated_columns: u64,
        is_recurring: bool,
    },
    ComparisonJoin(Box<LogicalComparisonJoin>),
    /// A join on an arbitrary condition (DuckDB's `LogicalAnyJoin`, a `LogicalJoin`).
    AnyJoin {
        join_type: JoinType,
        condition: Box<Expression>,
        /// The table index of the boolean column of a MARK join.
        mark_index: u64,
        left_projection_map: Vec<u64>,
        right_projection_map: Vec<u64>,
    },
    CrossProduct,
    PositionalJoin,
    DependentJoin(Box<LogicalDependentJoin>),
    /// `UNION`, `EXCEPT`, `INTERSECT` (the type is in `operator_type`).
    SetOperation {
        operator_type: LogicalOperatorType,
        table_index: u64,
        column_count: u64,
        setop_all: bool,
        allow_out_of_order: bool,
    },
    RecursiveCte {
        ctename: roastedduck_common::ByteString,
        table_index: u64,
        column_count: u64,
        union_all: bool,
        key_targets: Vec<Expression>,
        payload_aggregates: Vec<Expression>,
        /// Physical planning binds the equality keys after PREPARE.
        default_collation: String,
        correlated_columns: CorrelatedColumns,
        /// Whether the recursive part reads `recurring.<name>`.
        ref_recurring: bool,
    },
    MaterializedCte {
        ctename: roastedduck_common::ByteString,
        table_index: u64,
        column_count: u64,
        materialize: CteMaterialize,
        correlated_columns: CorrelatedColumns,
        /// A delim-join CTE whose consumers may be restricted to its deduplicated domain
        /// (DuckDB 2.0.1's `LogicalMaterializedCTE::filter_dependency`).
        filter_dependency: Option<CteFilterDependency>,
    },
    Explain {
        explain_type: ExplainType,
        explain_format: ExplainFormat,
        /// The plan before optimization, rendered when it was bound.
        logical_plan_unopt: roastedduck_common::ByteString,
        /// `EXPLAIN (SQL)`: the names of the explained statement's columns
        /// (`LogicalExplain::sql_output_names`).
        sql_output_names: Vec<roastedduck_common::ByteString>,
        /// `EXPLAIN (SQL)` of a plan without a SQL form returns no row instead of failing.
        allow_unsupported_sql: bool,
    },
    Prepare {
        name: roastedduck_common::ByteString,
        prepared: Arc<PreparedStatementData>,
    },
    Execute {
        prepared: Arc<PreparedStatementData>,
    },
    /// `SET name = value`.
    Set {
        name: roastedduck_common::ByteString,
        value: Value,
        scope: SetScope,
    },
    /// `RESET name`.
    Reset {
        name: roastedduck_common::ByteString,
        scope: SetScope,
    },
    /// `ATTACH`, options evaluated.
    Attach(Box<roastedduck_ast::AttachInfo>),
    Connect(Box<roastedduck_ast::ConnectInfo>),
    Disconnect,
    /// `CREATE / REGISTER / DESTROY EXTERNAL RESOURCE` (DuckDB 2.0.1's
    /// `LogicalExternalResource`).
    ExternalResource(Box<BoundExternalResource>),
    /// `DETACH`.
    Detach(roastedduck_ast::DetachInfo),
    /// `LOAD` / `INSTALL` (DuckDB's `LogicalSimple` of a `LoadInfo`).
    Load(Box<roastedduck_ast::LoadInfo>),
    /// `UPDATE EXTENSIONS` (DuckDB's `LogicalSimple`).
    UpdateExtensions(roastedduck_ast::UpdateExtensionsInfo),
    /// `ALTER DATABASE` (DuckDB's `LogicalSimple` of an `AlterDatabaseInfo`, run by the
    /// `DatabaseManager`): the database `catalog` of `info`.
    AlterDatabase(roastedduck_ast::AlterInfo),
    /// `BEGIN` / `COMMIT` / `ROLLBACK`.
    Transaction {
        info: TransactionInfo,
    },
    /// `DEALLOCATE name`.
    Deallocate {
        name: roastedduck_common::ByteString,
    },
    /// A `PRAGMA` call without a result.
    Pragma {
        name: roastedduck_common::ByteString,
        parameters: Vec<Value>,
    },
    /// `CREATE TABLE`, with the query of `CREATE TABLE AS` as child.
    CreateTable(Box<BoundCreateTableInfo>),
    /// `CREATE SCHEMA` / `CREATE VIEW` (DuckDB's `LogicalCreate`).
    Create {
        operator_type: LogicalOperatorType,
        info: Box<roastedduck_ast::CreateInfo>,
    },
    /// `DROP ...` (DuckDB's `LogicalSimple` of type `LOGICAL_DROP`).
    Drop(Box<roastedduck_ast::DropInfo>),
    CreateIndex(Box<LogicalCreateIndex>),
    /// `ALTER TABLE` / `ALTER VIEW` (DuckDB's `LogicalSimple` of type `LOGICAL_ALTER`).
    Alter(Box<LogicalAlter>),
    /// `CREATE SECRET` with its expressions evaluated (DuckDB's `LogicalCreateSecret`).
    CreateSecret(Box<CreateSecretInput>),
    Insert(Box<LogicalInsert>),
    Delete(Box<LogicalDelete>),
    Update(Box<LogicalUpdate>),
    MergeInto(Box<LogicalMergeInto>),
    /// `COPY ... TO`.
    CopyToFile(Box<LogicalCopyToFile>),
    /// `EXPORT DATABASE`.
    Export(Box<LogicalExport>),
    /// `VACUUM` / `ANALYZE` of a table's columns, scanned by the child (DuckDB's
    /// `LogicalVacuum` with its `column_id_map`).
    Vacuum(Box<LogicalVacuum>),
    /// A `FOR EACH ROW` trigger a statement fires (DuckDB 2.0.1's `LogicalTrigger`): child 0
    /// the affected rows, child 1 the body, whose `NEW`/`OLD` references are correlated with
    /// them. Rewritten into a dependent join before decorrelation.
    Trigger(Box<LogicalTrigger>),
    /// The expanded plan of a secure view (DuckDB 2.0.1's `LogicalSecureView`): it passes
    /// its child through and is an optimization barrier, nothing of the view's contents
    /// crossing it but what the view emits.
    SecureView(Box<LogicalSecureView>),
}

/// The boundary node of a secure view.
#[derive(Clone, Debug, Default)]
pub struct LogicalSecureView {
    /// SQL-visible inputs only. Never expand a secure view in exported SQL.
    pub source: Option<SecureViewSource>,
    /// The view's name, all that plans show of it.
    pub view_name: roastedduck_common::ByteString,
    /// The filters the optimizer pushed into the view, reported by the boundary node.
    pub pushed_filters: Vec<roastedduck_common::ByteString>,
    /// Whether the statistics of the emitted columns may cross the boundary: only if the
    /// view emits every row it reads (`AnalyzeStatistics`).
    pub propagate_statistics: bool,
}

/// Source expressions use table index zero and the original public column
/// positions, independent of the plan inside the view.
#[derive(Clone, Debug)]
pub struct SecureViewSource {
    pub name: roastedduck_ast::QualifiedName,
    pub types: Vec<LogicalType>,
    pub outputs: Vec<(ColumnBinding, Expression)>,
    pub filters: Vec<Expression>,
}

impl SecureViewSource {
    pub(crate) fn new(name: roastedduck_ast::QualifiedName, types: &[LogicalType], index: u64) -> Self {
        let outputs = types.iter().enumerate().map(|(i, ty)| {
            let column = i as u64;
            (ColumnBinding::new(index, column), Expression::column_ref("", ty.clone(), ColumnBinding::new(0, column), 0))
        }).collect();
        Self { name, types: types.to_vec(), outputs, filters: Vec::new() }
    }

    /// Save the caller's predicate before pushdown changes its input bindings.
    /// On an incomplete mapping the exporter rejects the entire boundary.
    pub fn retain_filter(&mut self, filter: &Expression) {
        fn resolve(expr: &mut Expression, outputs: &[(ColumnBinding, Expression)]) -> bool {
            if let ExpressionKind::ColumnRef(column) = &expr.kind {
                let Some((_, source)) = outputs.iter().find(|(key, _)| *key == column.binding) else {
                    return false;
                };
                if column.depth != 0 || !source.return_type.equals_including_collation(&expr.return_type) {
                    return false;
                }
                *expr = source.clone();
                return true;
            }
            let mut valid = true;
            expr.for_each_child_mut(|child| valid &= resolve(child, outputs));
            valid
        }
        let mut predicate = filter.clone();
        if resolve(&mut predicate, &self.outputs) {
            self.filters.push(predicate);
        }
    }
}

impl LogicalSecureView {
    /// Whether the plan emits every row it reads (DuckDB's `EmitsAllRows`): statistics
    /// gathered below a row-removing operator also cover rows the view hides.
    fn emits_all_rows(op: &LogicalOperator) -> bool {
        match &op.kind {
            // A nested view applies the rule to its own contents.
            LogicalKind::SecureView(_) => return true,
            LogicalKind::Projection { .. }
            | LogicalKind::Order { .. }
            | LogicalKind::ExpressionGet { .. }
            | LogicalKind::DummyScan { .. } => {}
            LogicalKind::Get(get) => {
                if !get.table_filters.is_empty()
                    || get.sample_options.is_some()
                    || get.dynamic_filters.is_some()
                    || !op.children.is_empty()
                {
                    return false;
                }
            }
            _ => return false,
        }
        op.children.iter().all(Self::emits_all_rows)
    }

    /// Decides for every secure view of the plan whether its statistics may cross it
    /// (DuckDB's `LogicalSecureView::AnalyzeStatistics`). Runs before anything is pushed
    /// into the views: a pushed filter is the caller's, not the view restricting its rows.
    pub fn analyze_statistics(plan: &mut LogicalOperator) {
        if let LogicalKind::SecureView(view) = &mut plan.kind {
            view.propagate_statistics = plan.children.first().is_some_and(Self::emits_all_rows);
        }
        roastedduck_common::stack::grow(|| {
            for child in &mut plan.children {
                Self::analyze_statistics(child);
            }
        });
    }
}

/// The trigger a [`LogicalKind::Trigger`] fires.
#[derive(Clone, Debug)]
pub struct LogicalTrigger {
    pub trigger_name: roastedduck_common::ByteString,
    pub timing: roastedduck_ast::TriggerTiming,
    pub event_type: roastedduck_ast::TriggerEventType,
    /// The `NEW`/`OLD` references of the body that correlate with child 0.
    pub correlated_columns: CorrelatedColumns,
}

/// A bound `VACUUM`/`ANALYZE` of a table.
#[derive(Clone, Debug)]
pub struct LogicalVacuum {
    pub table: Arc<roastedduck_catalog::CatalogEntry>,
    /// The physical column of each column the child produces.
    pub column_id_map: Vec<usize>,
    /// The statement, its columns listed (DuckDB's `info`).
    pub info: roastedduck_ast::VacuumInfo,
}

/// A bound `CREATE TABLE` (DuckDB's `BoundCreateTableInfo`): the table definition with
/// its column types bound and its foreign keys resolved.
#[derive(Clone, Debug)]
pub struct BoundCreateTableInfo {
    pub catalog: roastedduck_common::ByteString,
    pub schema: roastedduck_ast::SchemaKey,
    /// The `CREATE TABLE` info (`CreateInfoKind::Table`).
    pub info: roastedduck_ast::CreateInfo,
}

/// A foreign key bound to its tables (DuckDB's `BoundForeignKeyConstraint`).
#[derive(Clone, Debug)]
pub struct BoundForeignKeyInfo {
    pub fk_type: roastedduck_ast::ForeignKeyType,
    /// The schema name of the other table (`ForeignKeyInfo::schema`).
    pub schema: roastedduck_common::ByteString,
    pub table: roastedduck_common::ByteString,
    /// Key columns (physical indexes) of the referenced table.
    pub pk_keys: Vec<usize>,
    /// Key columns (physical indexes) of the referencing table.
    pub fk_keys: Vec<usize>,
}

/// A constraint bound to the physical columns of its table (DuckDB's `BoundConstraint`).
#[derive(Clone, Debug)]
pub enum BoundConstraint {
    NotNull(usize),
    /// `CHECK (expression)`; the expression refers to physical columns by index.
    Check {
        expression: Expression,
        bound_columns: Vec<usize>,
        /// The constraint as written, for error messages.
        text: roastedduck_common::ByteString,
    },
    Unique {
        keys: Vec<usize>,
        is_primary_key: bool,
    },
    ForeignKey(BoundForeignKeyInfo),
    /// The expression of a generated column, evaluated over appended rows so that values
    /// it cannot produce fail at INSERT (`VerifyGeneratedExpressionSuccess`).
    Generated {
        expression: Expression,
        /// `name TYPE AS (expression)`, for the error message.
        text: roastedduck_common::ByteString,
    },
}

/// The input of a secret function (DuckDB's `CreateSecretInput`): type, provider and
/// name lower-cased, the options evaluated.
#[derive(Clone, Debug)]
pub struct CreateSecretInput {
    pub secret_type: String,
    /// Empty for the type's default provider.
    pub provider: String,
    /// `IN storage`, or empty.
    pub storage: roastedduck_common::ByteString,
    pub name: roastedduck_common::ByteString,
    pub scope: Vec<String>,
    pub options: Vec<(roastedduck_common::ByteString, Value)>,
    pub on_conflict: roastedduck_ast::OnCreateConflict,
    pub persist_type: roastedduck_ast::SecretPersistType,
}

/// A bound `ALTER TABLE` / `ALTER VIEW`: the checks of DuckDB's
/// `DuckTableEntry::AlterEntry` are done while binding; what is left changes storage
/// and the catalog.
#[derive(Clone, Debug)]
pub struct LogicalAlter {
    pub catalog: roastedduck_common::ByteString,
    pub schema: roastedduck_ast::SchemaKey,
    /// The altered entry; `None` with `IF EXISTS` when it does not exist.
    pub entry: Option<Arc<roastedduck_catalog::CatalogEntry>>,
    pub action: AlterAction,
    /// Whether the alter is allowed while other entries (indexes) depend on the table
    /// (`DependencyManager::AlterObject`: ADD COLUMN and SET DEFAULT).
    pub dependents_allowed: bool,
    /// The statement with the entry's catalog and schema filled in, as the WAL logs it.
    pub info: Option<Box<roastedduck_ast::AlterInfo>>,
    /// The dependencies an altered table stores when the `ALTER` binds it again; `None`
    /// keeps the table's.
    pub dependencies: Option<AlterDependencies>,
}

/// The dependencies a table stores after an `ALTER` that binds it again
/// (`Binder::BindCreateTableInfo` of the altered table's `GetInfo()`).
#[derive(Clone, Debug)]
pub struct AlterDependencies {
    /// The dependencies the new version of the table stores.
    pub stored: Vec<roastedduck_ast::LogicalDependency>,
    /// Whether the dependency manager takes them too (`AlterInfo::new_dependencies`, set
    /// by `SetAlterDependencies`); otherwise it keeps the table's.
    pub replace_manager: bool,
}

/// What an `ALTER` does. `definition` is the table's new definition (without storage).
#[derive(Clone, Debug)]
pub enum AlterAction {
    /// Nothing (`IF EXISTS` / `IF NOT EXISTS` found nothing to do).
    Nothing,
    /// `ALTER SCHEMA ... SET / RESET (options)` of a DuckDB schema, which has none
    /// (`DuckCatalog::AlterSchema`).
    SchemaOptions { reset: bool },
    /// `RENAME TO`.
    Rename(roastedduck_common::ByteString),
    /// `COMMENT ON <entry> IS value`.
    SetComment(roastedduck_types::Value),
    /// `COMMENT ON COLUMN <table or view>.column IS value`.
    SetColumnComment {
        column: roastedduck_common::ByteString,
        comment: roastedduck_types::Value,
    },
    /// `ALTER SEQUENCE ... OWNED BY schema.name`.
    ChangeOwnership {
        owner_schema: roastedduck_ast::SchemaKey,
        owner_name: roastedduck_common::ByteString,
    },
    /// A new definition over the same data (rename column, defaults, drop NOT NULL).
    Definition(roastedduck_catalog::TableEntry),
    /// `ADD COLUMN`, filled with `default`.
    AddColumn {
        definition: roastedduck_catalog::TableEntry,
        name: roastedduck_common::ByteString,
        logical_type: LogicalType,
        default: Expression,
    },
    /// `DROP COLUMN` of a physical column.
    RemoveColumn {
        definition: roastedduck_catalog::TableEntry,
        column: usize,
    },
    /// `ALTER COLUMN ... TYPE`: physical column `column` becomes `target`, computed by
    /// `expression` over the physical columns `bound_columns`.
    AlterType {
        definition: roastedduck_catalog::TableEntry,
        column: usize,
        target: LogicalType,
        expression: Expression,
        bound_columns: Vec<usize>,
    },
    /// `ALTER COLUMN ... SET NOT NULL` of a physical column without NOT NULL.
    SetNotNull {
        definition: roastedduck_catalog::TableEntry,
        column: usize,
    },
    /// `ADD PRIMARY KEY or ADD UNIQUE`: an index named `index_name` over the physical `keys`.
    AddUniqueConstraint {
        is_primary: bool,
        definition: roastedduck_catalog::TableEntry,
        keys: Vec<usize>,
        index_name: roastedduck_common::ByteString,
        /// The conflicting constraint, if any. Report it after index validation.
        existing: Option<roastedduck_common::ByteString>,
    },
}

impl AlterAction {
    /// The table's new definition, for the actions that change it.
    pub fn definition(&self) -> Option<&roastedduck_catalog::TableEntry> {
        match self {
            Self::Definition(definition)
            | Self::AddColumn { definition, .. }
            | Self::RemoveColumn { definition, .. }
            | Self::AlterType { definition, .. }
            | Self::SetNotNull { definition, .. }
            | Self::AddUniqueConstraint { definition, .. } => Some(definition),
            _ => None,
        }
    }
}

/// `CREATE INDEX` (DuckDB's `LogicalCreateIndex`). The table is scanned by the index
/// build itself.
#[derive(Clone, Debug)]
pub struct LogicalCreateIndex {
    /// The statement (`CreateInfoKind::Index`) with catalog and schema resolved;
    /// `column_ids` are the physical columns the keys read.
    pub info: roastedduck_ast::CreateInfo,
    pub table: Arc<roastedduck_catalog::CatalogEntry>,
    /// The key expressions, referencing the table's physical columns by index.
    pub expressions: Vec<Expression>,
    /// The key expressions over `scan`'s columns (DuckDB's `unbound_expressions`).
    pub unbound_expressions: Vec<Expression>,
    /// The scan of the indexed table with its row ids (DuckDB's child `LogicalGet`),
    /// which serialized plans show; the index build reads the table itself.
    pub scan: Box<LogicalOperator>,
}

/// `INSERT` (DuckDB's `LogicalInsert`).
#[derive(Clone, Debug)]
pub struct LogicalInsert {
    pub table: Arc<roastedduck_catalog::CatalogEntry>,
    /// The catalog and schema of `table`.
    pub catalog: roastedduck_common::ByteString,
    pub schema: roastedduck_ast::SchemaKey,
    pub table_index: u64,
    /// For each physical column, the input column holding its value, or `None` to use the
    /// default; empty when the input holds every column in order.
    pub column_index_map: Vec<Option<usize>>,
    pub expected_types: Vec<LogicalType>,
    /// The default of each physical column.
    pub bound_defaults: Vec<Expression>,
    pub bound_constraints: Vec<BoundConstraint>,
    pub return_chunk: bool,
}

/// `DELETE` (DuckDB's `LogicalDelete`); `expressions` holds the row id reference, then
/// the columns `RETURNING` reads.
#[derive(Clone, Debug)]
pub struct LogicalDelete {
    pub table: Arc<roastedduck_catalog::CatalogEntry>,
    /// The catalog and schema of `table`.
    pub catalog: roastedduck_common::ByteString,
    pub schema: roastedduck_ast::SchemaKey,
    pub table_index: u64,
    pub bound_constraints: Vec<BoundConstraint>,
    pub return_chunk: bool,
    /// The expression of each physical column with `RETURNING`: the scan passes the deleted
    /// rows on. Empty in plans of older clients, whose rows are fetched by row id.
    pub return_columns: Vec<u64>,
}

/// `UPDATE` (DuckDB's `LogicalUpdate`); `expressions` holds the new value of each column
/// in `columns`, and the input's last column is the row id.
#[derive(Clone, Debug)]
pub struct LogicalUpdate {
    pub table: Arc<roastedduck_catalog::CatalogEntry>,
    /// The catalog and schema of `table`.
    pub catalog: roastedduck_common::ByteString,
    pub schema: roastedduck_ast::SchemaKey,
    pub table_index: u64,
    /// The updated physical columns.
    pub columns: Vec<usize>,
    pub bound_defaults: Vec<Expression>,
    pub bound_constraints: Vec<BoundConstraint>,
    pub update_is_del_and_insert: bool,
    pub return_chunk: bool,
    /// Whether the update also returns the rows' old values (the stored columns, after the
    /// new row): the base `UPDATE` of a trigger chain with `REFERENCING OLD TABLE`
    /// (`capture_old_rows`).
    pub capture_old_rows: bool,
}

/// One `WHEN ... THEN ...` of a bound `MERGE INTO` (DuckDB's `BoundMergeIntoAction`).
/// Expressions reference the columns of the merge's input projection.
#[derive(Clone, Debug)]
pub struct BoundMergeIntoAction {
    pub action_type: roastedduck_ast::MergeActionType,
    /// The `AND ...` condition, if any.
    pub condition: Option<Expression>,
    /// The updated physical columns (UPDATE).
    pub columns: Vec<usize>,
    /// The new values (UPDATE, in `columns` order), the inserted values (INSERT) or the
    /// error message (ERROR).
    pub expressions: Vec<Expression>,
    /// For each physical column, the INSERT expression holding its value, or `None` for
    /// the default; empty when the expressions cover every column in order.
    pub column_index_map: Vec<Option<usize>>,
    pub update_is_del_and_insert: bool,
}

/// `MERGE INTO` (DuckDB's `LogicalMergeInto`). Its child is a projection whose column
/// `row_id_start` is the target's row id (NULL when there is no matching target row).
#[derive(Clone, Debug)]
pub struct LogicalMergeInto {
    pub table: Arc<roastedduck_catalog::CatalogEntry>,
    /// The catalog and schema of `table`.
    pub catalog: roastedduck_common::ByteString,
    pub schema: roastedduck_ast::SchemaKey,
    pub table_index: u64,
    /// The default of each physical column.
    pub bound_defaults: Vec<Expression>,
    pub row_id_start: usize,
    /// Projection positions of the stored target columns for DELETE RETURNING.
    pub delete_return_columns: Vec<u64>,
    /// The input column that is NULL for target rows without a matching source row.
    pub source_marker: Option<usize>,
    pub bound_constraints: Vec<BoundConstraint>,
    pub return_chunk: bool,
    pub actions: std::collections::BTreeMap<roastedduck_ast::MergeActionCondition, Vec<BoundMergeIntoAction>>,
}

impl LogicalInsert {
    fn table_types(&self) -> Vec<LogicalType> {
        table_types(&self.table)
    }
}

/// The types of the stored columns of a table entry.
pub fn table_types(entry: &roastedduck_catalog::CatalogEntry) -> Vec<LogicalType> {
    match &entry.kind {
        roastedduck_catalog::EntryKind::Table(table) => table.physical_types(),
        _ => Vec::new(),
    }
}

/// What a `PIVOT` computes (DuckDB's `BoundPivotInfo`).
#[derive(Clone, Debug, Default)]
pub struct BoundPivotInfo {
    pub group_count: u64,
    pub types: Vec<LogicalType>,
    pub pivot_values: Vec<roastedduck_common::ByteString>,
    pub aggregates: Vec<Expression>,
}

/// The consumers of a delim-join CTE: its rows are read by `row_scan`, and `domain_scan`
/// reads them only to deduplicate the correlation domain. A filter on the row scan may then
/// enter the CTE's definition although the domain scan is unfiltered (DuckDB 2.0.1's
/// `CTEFilterDependency`, `logical_materialized_cte.hpp`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CteFilterDependency {
    pub row_scan: u64,
    pub domain_scan: u64,
}

impl CteFilterDependency {
    /// Whether the CTE's consumers are exactly the row scan and the domain scan, once each
    /// (DuckDB's `CTEFilterDependency::MatchesConsumers`); `references` are the table
    /// indexes of the CTE's references.
    pub fn matches_consumers(&self, references: &[u64]) -> bool {
        if references.len() != 2 {
            return false;
        }
        let row = references
            .iter()
            .filter(|&&reference| reference == self.row_scan)
            .count();
        let domain = references
            .iter()
            .filter(|&&reference| reference == self.domain_scan)
            .count();
        row == 1 && domain == 1
    }
}

/// A node of a logical plan (DuckDB's `LogicalOperator`).
#[derive(Debug)]
pub struct LogicalOperator {
    pub kind: LogicalKind,
    pub children: Vec<LogicalOperator>,
    pub expressions: Vec<Expression>,
    /// Output column types, filled by [`LogicalOperator::resolve_operator_types`].
    pub types: Vec<LogicalType>,
    pub estimated_cardinality: Option<u64>,
    /// Identifies this operator in analyses keyed by operator (DuckDB keys them by the
    /// operator's address); unique per created or cloned operator.
    node_id: u64,
}

/// The next operator identity.
fn next_node_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl Clone for LogicalOperator {
    fn clone(&self) -> Self {
        Self {
            kind: self.kind.clone(),
            children: self.children.clone(),
            expressions: self.expressions.clone(),
            types: self.types.clone(),
            estimated_cardinality: self.estimated_cardinality,
            node_id: next_node_id(),
        }
    }
}

pub(crate) fn map_list<T: Clone>(items: Vec<T>, projection_map: &[u64]) -> Vec<T> {
    if projection_map.is_empty() {
        return items;
    }
    projection_map
        .iter()
        .filter_map(|&index| items.get(index as usize).cloned())
        .collect()
}

impl LogicalOperator {
    /// The operator's identity (see [`LogicalOperator::node_id`]).
    pub const fn node_id(&self) -> u64 {
        self.node_id
    }

    /// A materialized scan starts with every source column in physical order.
    pub fn chunk_get(table_index: u64, chunk_types: Vec<LogicalType>, collection: impl Into<SharedChunks>) -> Self {
        Self::new(LogicalKind::ChunkGet {
            table_index,
            column_ids: (0..chunk_types.len() as u64).collect(),
            chunk_types,
            collection: collection.into(),
        })
    }

    /// An operator without children or expressions.
    pub fn new(kind: LogicalKind) -> Self {
        Self {
            node_id: next_node_id(),
            kind,
            children: Vec::new(),
            expressions: Vec::new(),
            types: Vec::new(),
            estimated_cardinality: None,
        }
    }

    /// An operator with the given expressions.
    #[must_use]
    pub fn with_expressions(mut self, expressions: Vec<Expression>) -> Self {
        self.expressions = expressions;
        self
    }

    /// An operator with the given children.
    #[must_use]
    pub fn with_children(mut self, children: Vec<Self>) -> Self {
        self.children = children;
        self
    }

    /// Appends a child (DuckDB's `AddChild`).
    pub fn add_child(&mut self, child: Self) {
        self.children.push(child);
    }

    /// `LOGICAL_PROJECTION` over `child`.
    pub fn projection(table_index: u64, expressions: Vec<Expression>, child: Self) -> Self {
        Self::new(LogicalKind::Projection { table_index })
            .with_expressions(expressions)
            .with_children(vec![child])
    }

    /// `LOGICAL_FILTER` with one predicate over `child`, split at its ANDs (DuckDB's
    /// `LogicalFilter(expression)`).
    pub fn filter(predicate: Expression, child: Self) -> Self {
        let mut expressions = vec![predicate];
        split_predicates(&mut expressions);
        Self::new(LogicalKind::Filter {
            projection_map: Vec::new(),
        })
        .with_expressions(expressions)
        .with_children(vec![child])
    }

    /// `LOGICAL_ANY_JOIN` of two inputs on `condition` (DuckDB's `LogicalAnyJoin`).
    pub fn any_join(join_type: JoinType, condition: Expression, left: Self, right: Self) -> Self {
        Self::new(LogicalKind::AnyJoin {
            join_type,
            condition: Box::new(condition),
            mark_index: 0,
            left_projection_map: Vec::new(),
            right_projection_map: Vec::new(),
        })
        .with_children(vec![left, right])
    }

    /// `LOGICAL_CROSS_PRODUCT` of two inputs; a dummy scan (one row, no columns) on
    /// either side is dropped (DuckDB's `LogicalCrossProduct::Create`).
    pub fn cross_product(left: Self, right: Self) -> Self {
        if matches!(left.kind, LogicalKind::DummyScan { .. }) {
            return right;
        }
        if matches!(right.kind, LogicalKind::DummyScan { .. }) {
            return left;
        }
        Self::new(LogicalKind::CrossProduct).with_children(vec![left, right])
    }

    /// Classify individual operators before physical planning consumes
    /// expressions and assigns random seeds to unseeded samples. The
    /// recursive scheduler propagates these flags across dependencies.
    pub fn repeatable_operator(&self) -> bool {
        use LogicalOperatorType as T;
        let repeatable = match &self.kind {
            LogicalKind::Get(get) => {
                get.dynamic_filters.is_none()
                    && get
                        .sample_options
                        .as_ref()
                        .is_none_or(|options| options.repeatable)
                    && (get.table.is_some()
                        || get
                            .function
                            .is_repeatable
                            .is_some_and(|test| test(get.bind_data.as_deref())))
            }
            LogicalKind::Sample { sample_options } => sample_options.repeatable,
            LogicalKind::MaterializedCte { .. } => true,
            _ => matches!(
                self.operator_type(),
                T::LogicalProjection
                    | T::LogicalFilter
                    | T::LogicalAggregateAndGroupBy
                    | T::LogicalUnnest
                    | T::LogicalOrderBy
                    | T::LogicalDistinct
                    | T::LogicalWindow
                    | T::LogicalPivot
                    | T::LogicalChunkGet
                    | T::LogicalExpressionGet
                    | T::LogicalDummyScan
                    | T::LogicalEmptyResult
                    | T::LogicalCteRef
                    | T::LogicalComparisonJoin
                    | T::LogicalAnyJoin
                    | T::LogicalCrossProduct
                    | T::LogicalAsofJoin
                    | T::LogicalUnion
                    | T::LogicalExcept
                    | T::LogicalIntersect
                    | T::LogicalSecureView
            ),
        };
        let mut stable = repeatable;
        if stable {
            self.for_each_expression(|expr| stable &= !expr.is_volatile());
        }
        stable
    }

    /// True only when every input may safely be evaluated again.
    pub fn repeatable_subtree(&self) -> bool {
        self.repeatable_operator()
            && roastedduck_common::stack::grow(|| self.children.iter().all(Self::repeatable_subtree))
    }

    /// Whether an expression of this operator or below is volatile (DuckDB's
    /// `HasVolatileExpressions`).
    pub fn has_volatile_expressions(&self) -> bool {
        let mut is_volatile = false;
        self.for_each_expression(|expression| is_volatile = is_volatile || expression.is_volatile());
        is_volatile
            || roastedduck_common::stack::grow(|| self.children.iter().any(Self::has_volatile_expressions))
    }

    /// Whether an operator of type `ty` is in the plan.
    pub fn contains_operator(&self, ty: LogicalOperatorType) -> bool {
        self.operator_type() == ty || self.children.iter().any(|child| child.contains_operator(ty))
    }

    /// Whether the plan writes anything: an `INSERT`, `UPDATE`, `DELETE`, `MERGE INTO` or
    /// `COPY ... TO` anywhere in it (DuckDB's `LogicalOperator::HasSideEffects`).
    pub fn has_side_effects(&self) -> bool {
        use LogicalOperatorType as T;
        matches!(
            self.operator_type(),
            T::LogicalInsert
                | T::LogicalUpdate
                | T::LogicalDelete
                | T::LogicalMergeInto
                | T::LogicalCopyToFile
        ) || self.children.iter().any(Self::has_side_effects)
    }

    /// The operator's type (DuckDB's `LogicalOperator::type`).
    pub fn operator_type(&self) -> LogicalOperatorType {
        use LogicalOperatorType as T;
        match &self.kind {
            LogicalKind::Projection { .. } => T::LogicalProjection,
            LogicalKind::Filter { .. } => T::LogicalFilter,
            LogicalKind::Aggregate(_) => T::LogicalAggregateAndGroupBy,
            LogicalKind::Window { .. } => T::LogicalWindow,
            LogicalKind::Unnest { .. } => T::LogicalUnnest,
            LogicalKind::Limit { .. } => T::LogicalLimit,
            LogicalKind::Order { .. } => T::LogicalOrderBy,
            LogicalKind::TopN { .. } => T::LogicalTopN,
            LogicalKind::Distinct { .. } => T::LogicalDistinct,
            LogicalKind::Sample { .. } => T::LogicalSample,
            LogicalKind::Pivot { .. } => T::LogicalPivot,
            LogicalKind::Get(_) => T::LogicalGet,
            LogicalKind::ChunkGet { .. } => T::LogicalChunkGet,
            LogicalKind::DelimGet { .. } => T::LogicalDelimGet,
            LogicalKind::ExpressionGet { .. } => T::LogicalExpressionGet,
            LogicalKind::DummyScan { .. } => T::LogicalDummyScan,
            LogicalKind::EmptyResult { .. } => T::LogicalEmptyResult,
            LogicalKind::CteRef { .. } => T::LogicalCteRef,
            LogicalKind::ComparisonJoin(join) => join.operator_type,
            LogicalKind::AnyJoin { .. } => T::LogicalAnyJoin,
            LogicalKind::CrossProduct => T::LogicalCrossProduct,
            LogicalKind::PositionalJoin => T::LogicalPositionalJoin,
            LogicalKind::DependentJoin(_) => T::LogicalDependentJoin,
            LogicalKind::SetOperation { operator_type, .. } | LogicalKind::Create { operator_type, .. } => {
                *operator_type
            }
            LogicalKind::RecursiveCte { .. } => T::LogicalRecursiveCte,
            LogicalKind::MaterializedCte { .. } => T::LogicalMaterializedCte,
            LogicalKind::Explain { .. } => T::LogicalExplain,
            LogicalKind::Prepare { .. } => T::LogicalPrepare,
            LogicalKind::Execute { .. } => T::LogicalExecute,
            LogicalKind::Set { .. } => T::LogicalSet,
            LogicalKind::Reset { .. } => T::LogicalReset,
            LogicalKind::Attach(_) => T::LogicalAttach,
            LogicalKind::Connect(_) => T::LogicalConnect,
            LogicalKind::Disconnect => T::LogicalDisconnect,
            LogicalKind::ExternalResource(_) => T::LogicalExternalResource,
            LogicalKind::Detach(_) => T::LogicalDetach,
            LogicalKind::Load(_) => T::LogicalLoad,
            LogicalKind::UpdateExtensions(_) => T::LogicalUpdateExtensions,
            LogicalKind::Transaction { .. } => T::LogicalTransaction,
            LogicalKind::Deallocate { .. } | LogicalKind::Drop(_) => T::LogicalDrop,
            LogicalKind::Pragma { .. } => T::LogicalPragma,
            LogicalKind::CreateSecret(_) => T::LogicalCreateSecret,
            LogicalKind::CreateTable(_) => T::LogicalCreateTable,
            LogicalKind::CreateIndex(_) => T::LogicalCreateIndex,
            LogicalKind::Alter(_) | LogicalKind::AlterDatabase(_) => T::LogicalAlter,
            LogicalKind::Insert(_) => T::LogicalInsert,
            LogicalKind::Delete(_) => T::LogicalDelete,
            LogicalKind::Update(_) => T::LogicalUpdate,
            LogicalKind::MergeInto(_) => T::LogicalMergeInto,
            LogicalKind::CopyToFile(_) => T::LogicalCopyToFile,
            LogicalKind::Export(_) => T::LogicalExport,
            LogicalKind::Vacuum(_) => T::LogicalVacuum,
            LogicalKind::Trigger(_) => T::LogicalTrigger,
            LogicalKind::SecureView(_) => T::LogicalSecureView,
        }
    }

    /// The join type of a join operator.
    pub fn join_type(&self) -> Option<JoinType> {
        match &self.kind {
            LogicalKind::ComparisonJoin(join) => Some(join.join_type),
            LogicalKind::AnyJoin { join_type, .. } => Some(*join_type),
            LogicalKind::DependentJoin(dependent) => Some(dependent.join.join_type),
            _ => None,
        }
    }

    fn child_bindings(&self, index: usize) -> Vec<ColumnBinding> {
        self.children
            .get(index)
            .map(Self::column_bindings)
            .unwrap_or_default()
    }

    fn child_types(&self, index: usize) -> Vec<LogicalType> {
        self.children
            .get(index)
            .map(|child| child.types.clone())
            .unwrap_or_default()
    }

    /// The bindings of the columns this operator outputs (DuckDB's `GetColumnBindings`).
    pub fn column_bindings(&self) -> Vec<ColumnBinding> {
        match &self.kind {
            LogicalKind::Projection { table_index } => {
                generate_column_bindings(*table_index, self.expressions.len())
            }
            LogicalKind::Filter { projection_map } | LogicalKind::Order { projection_map, .. } => {
                map_list(self.child_bindings(0), projection_map)
            }
            LogicalKind::Aggregate(aggregate) => {
                let mut bindings = generate_column_bindings(aggregate.group_index, aggregate.groups.len());
                bindings.extend(generate_column_bindings(
                    aggregate.aggregate_index,
                    self.expressions.len(),
                ));
                bindings.extend(generate_column_bindings(
                    aggregate.groupings_index,
                    aggregate.grouping_functions.len(),
                ));
                bindings
            }
            LogicalKind::Window { window_index: index } | LogicalKind::Unnest { unnest_index: index } => {
                let mut bindings = self.child_bindings(0);
                bindings.extend(generate_column_bindings(*index, self.expressions.len()));
                bindings
            }
            LogicalKind::Limit { .. }
            | LogicalKind::TopN { .. }
            | LogicalKind::Distinct { .. }
            | LogicalKind::Sample { .. }
            | LogicalKind::Trigger(_)
            | LogicalKind::SecureView(_) => self.child_bindings(0),
            LogicalKind::Pivot {
                pivot_index,
                bound_pivot,
            } => generate_column_bindings(*pivot_index, bound_pivot.types.len()),
            LogicalKind::Get(get) => {
                if get.column_ids.is_empty() {
                    return vec![ColumnBinding::new(get.table_index, 0)];
                }
                let mut bindings = if get.projection_ids.is_empty() {
                    generate_column_bindings(get.table_index, get.column_ids.len())
                } else {
                    get.projection_ids
                        .iter()
                        .map(|&id| ColumnBinding::new(get.table_index, id))
                        .collect()
                };
                if !get.projected_input.is_empty() {
                    let child = self.child_bindings(0);
                    bindings.extend(
                        get.projected_input
                            .iter()
                            .filter_map(|&entry| child.get(entry as usize).copied()),
                    );
                }
                bindings
            }
            LogicalKind::ChunkGet {
                table_index,
                column_ids,
                ..
            } => generate_column_bindings(*table_index, column_ids.len()),
            LogicalKind::DelimGet {
                table_index,
                chunk_types,
            }
            | LogicalKind::CteRef {
                table_index,
                chunk_types,
                ..
            } => generate_column_bindings(*table_index, chunk_types.len()),
            LogicalKind::ExpressionGet {
                table_index,
                expr_types,
                ..
            } => generate_column_bindings(*table_index, expr_types.len()),
            LogicalKind::DummyScan { table_index } => vec![ColumnBinding::new(*table_index, 0)],
            LogicalKind::EmptyResult { bindings, .. } => bindings.clone(),
            LogicalKind::ComparisonJoin(join) => self.join_bindings(
                join.join_type,
                join.mark_index,
                &join.left_projection_map,
                &join.right_projection_map,
            ),
            LogicalKind::AnyJoin {
                join_type,
                mark_index,
                left_projection_map,
                right_projection_map,
                ..
            } => self.join_bindings(*join_type, *mark_index, left_projection_map, right_projection_map),
            LogicalKind::DependentJoin(dependent) => self.join_bindings(
                dependent.join.join_type,
                dependent.join.mark_index,
                &dependent.join.left_projection_map,
                &dependent.join.right_projection_map,
            ),
            LogicalKind::CrossProduct | LogicalKind::PositionalJoin => {
                let mut bindings = self.child_bindings(0);
                bindings.extend(self.child_bindings(1));
                bindings
            }
            LogicalKind::SetOperation {
                table_index,
                column_count,
                ..
            }
            | LogicalKind::RecursiveCte {
                table_index,
                column_count,
                ..
            } => generate_column_bindings(*table_index, *column_count as usize),
            LogicalKind::MaterializedCte { .. } => self.child_bindings(1),
            LogicalKind::Explain { .. } => vec![ColumnBinding::new(0, 0), ColumnBinding::new(0, 1)],
            LogicalKind::Execute { prepared } => generate_column_bindings(0, prepared.types.len()),
            LogicalKind::Load(info) if info.load_type == roastedduck_ast::LoadType::CreateRepository => {
                generate_column_bindings(0, 3)
            }
            LogicalKind::Prepare { .. }
            | LogicalKind::Export(_)
            | LogicalKind::Vacuum(_)
            | LogicalKind::Set { .. }
            | LogicalKind::Reset { .. }
            | LogicalKind::Connect(_)
            | LogicalKind::Disconnect
            | LogicalKind::Attach(_)
            | LogicalKind::ExternalResource(_)
            | LogicalKind::Detach(_)
            | LogicalKind::Load(_)
            | LogicalKind::UpdateExtensions(_)
            | LogicalKind::AlterDatabase(_)
            | LogicalKind::Transaction { .. }
            | LogicalKind::Deallocate { .. }
            | LogicalKind::Pragma { .. }
            | LogicalKind::CreateSecret(_)
            | LogicalKind::CreateTable(_)
            | LogicalKind::CreateIndex(_)
            | LogicalKind::Alter(_)
            | LogicalKind::Create { .. }
            | LogicalKind::Drop(_) => vec![ColumnBinding::new(0, 0)],
            LogicalKind::Insert(insert) => {
                modify_bindings(insert.return_chunk, insert.table_index, &insert.table)
            }
            // 2.0.1: a DELETE with RETURNING also outputs the table's virtual columns (`rowid`).
            LogicalKind::Delete(delete) if delete.return_chunk => {
                generate_column_bindings(delete.table_index, table_types(&delete.table).len() + 1)
            }
            LogicalKind::Delete(delete) => {
                modify_bindings(delete.return_chunk, delete.table_index, &delete.table)
            }
            // Captured old values follow the new row.
            LogicalKind::Update(update) if update.capture_old_rows => {
                generate_column_bindings(update.table_index, 2 * table_types(&update.table).len())
            }
            LogicalKind::Update(update) => {
                modify_bindings(update.return_chunk, update.table_index, &update.table)
            }
            LogicalKind::CopyToFile(copy) => {
                generate_column_bindings(copy.table_index, copy.return_type.types().len())
            }
            LogicalKind::MergeInto(merge) => {
                if merge.return_chunk {
                    generate_column_bindings(merge.table_index, table_types(&merge.table).len() + 1)
                } else {
                    vec![ColumnBinding::new(0, 0)]
                }
            }
        }
    }

    /// The single table index all output columns share (DuckDB's `GetRootIndex`).
    pub fn root_index(&self) -> Result<u64> {
        let bindings = self.column_bindings();
        let first = bindings
            .first()
            .ok_or_else(|| Error::internal("Empty bindings in GetRootIndex"))?
            .table_index;
        if bindings.iter().any(|binding| binding.table_index != first) {
            return Err(Error::internal("GetRootIndex - multiple column bindings found"));
        }
        Ok(first)
    }

    /// DuckDB's `LogicalJoin::GetColumnBindings`.
    fn join_bindings(
        &self,
        join_type: JoinType,
        mark_index: u64,
        left_projection_map: &[u64],
        right_projection_map: &[u64],
    ) -> Vec<ColumnBinding> {
        let mut left = map_list(self.child_bindings(0), left_projection_map);
        match join_type {
            JoinType::Semi | JoinType::Anti => left,
            JoinType::Mark => {
                left.push(ColumnBinding::new(mark_index, 0));
                left
            }
            _ => {
                let right = map_list(self.child_bindings(1), right_projection_map);
                if matches!(join_type, JoinType::RightSemi | JoinType::RightAnti) {
                    return right;
                }
                left.extend(right);
                left
            }
        }
    }

    /// DuckDB's `LogicalJoin::ResolveTypes`.
    fn join_types(&self, join_type: JoinType, left_map: &[u64], right_map: &[u64]) -> Vec<LogicalType> {
        let mut left = map_list(self.child_types(0), left_map);
        match join_type {
            JoinType::Semi | JoinType::Anti => left,
            JoinType::Mark => {
                left.push(LogicalType::BOOLEAN);
                left
            }
            _ => {
                let right = map_list(self.child_types(1), right_map);
                if matches!(join_type, JoinType::RightSemi | JoinType::RightAnti) {
                    return right;
                }
                left.extend(right);
                left
            }
        }
    }

    /// Computes `types` from the children's types and the expressions (DuckDB's
    /// `ResolveTypes`).
    fn resolve_types(&mut self) {
        if let LogicalKind::Get(get) = &mut self.kind {
            get.sync_column_ids();
            get.shared_column_ids = None;
            if get.column_ids.is_empty() {
                // No projection: scan any column to know how many rows there are.
                get.column_ids.push(ColumnIndex::new(COLUMN_IDENTIFIER_ROW_ID));
            }
        }
        let expression_types = || {
            self.expressions
                .iter()
                .map(|e| e.return_type.clone())
                .collect::<Vec<_>>()
        };
        self.types = match &self.kind {
            LogicalKind::Projection { .. } => expression_types(),
            LogicalKind::Filter { projection_map } | LogicalKind::Order { projection_map, .. } => {
                map_list(self.child_types(0), projection_map)
            }
            LogicalKind::Aggregate(aggregate) => {
                let mut types: Vec<LogicalType> =
                    aggregate.groups.iter().map(|g| g.return_type.clone()).collect();
                types.extend(expression_types());
                types.extend(std::iter::repeat_n(
                    LogicalType::BIGINT,
                    aggregate.grouping_functions.len(),
                ));
                types
            }
            LogicalKind::Window { .. } | LogicalKind::Unnest { .. } => {
                let mut types = self.child_types(0);
                types.extend(expression_types());
                types
            }
            LogicalKind::Limit { .. }
            | LogicalKind::TopN { .. }
            | LogicalKind::Distinct { .. }
            | LogicalKind::Sample { .. }
            | LogicalKind::SetOperation { .. }
            | LogicalKind::Trigger(_)
            | LogicalKind::SecureView(_) => self.child_types(0),
            LogicalKind::RecursiveCte {
                key_targets,
                payload_aggregates,
                ..
            } => {
                let mut types = self.child_types(0);
                let mut payload = payload_aggregates.iter();
                for (i, ty) in types.iter_mut().enumerate() {
                    if !key_targets.iter().any(|key| match &key.kind {
                        crate::ExpressionKind::ColumnRef(col) => col.binding.column_index == i as u64,
                        crate::ExpressionKind::Reference(col) => col.index == i as u64,
                        _ => false,
                    }) && let Some(aggregate) = payload.next()
                    {
                        *ty = aggregate.return_type.clone();
                    }
                }
                types
            }
            LogicalKind::MaterializedCte { .. } => self.child_types(1),
            LogicalKind::Pivot { bound_pivot, .. } => bound_pivot.types.clone(),
            LogicalKind::Get(get) => {
                let mut types: Vec<LogicalType> = if get.projection_ids.is_empty() {
                    get.column_ids
                        .iter()
                        .map(|column| get.column_type(column))
                        .collect()
                } else {
                    get.projection_ids
                        .iter()
                        .filter_map(|&id| get.column_ids.get(id as usize))
                        .map(|column| get.column_type(column))
                        .collect()
                };
                let input = self
                    .children
                    .first()
                    .map(|child| child.types.clone())
                    .unwrap_or_default();
                types.extend(
                    get.projected_input
                        .iter()
                        .filter_map(|&entry| input.get(entry as usize).cloned()),
                );
                types
            }
            LogicalKind::ChunkGet { chunk_types, column_ids, .. } => column_ids.iter().map(|&id| chunk_types[id as usize].clone()).collect(),
            LogicalKind::DelimGet { chunk_types, .. }
            | LogicalKind::CteRef { chunk_types, .. } => chunk_types.clone(),
            LogicalKind::ExpressionGet { expr_types, .. } => expr_types.clone(),
            LogicalKind::DummyScan { .. } => vec![LogicalType::INTEGER],
            LogicalKind::EmptyResult { return_types, .. } => return_types.clone(),
            LogicalKind::ComparisonJoin(join) => {
                let (join_type, left, right) = (
                    join.join_type,
                    join.left_projection_map.clone(),
                    join.right_projection_map.clone(),
                );
                self.join_types(join_type, &left, &right)
            }
            LogicalKind::AnyJoin {
                join_type,
                left_projection_map,
                right_projection_map,
                ..
            } => {
                let (join_type, left, right) = (
                    *join_type,
                    left_projection_map.clone(),
                    right_projection_map.clone(),
                );
                self.join_types(join_type, &left, &right)
            }
            LogicalKind::DependentJoin(dependent) => {
                let (join_type, left, right) = (
                    dependent.join.join_type,
                    dependent.join.left_projection_map.clone(),
                    dependent.join.right_projection_map.clone(),
                );
                self.join_types(join_type, &left, &right)
            }
            LogicalKind::CrossProduct | LogicalKind::PositionalJoin => {
                let mut types = self.child_types(0);
                types.extend(self.child_types(1));
                types
            }
            LogicalKind::Explain { .. } => vec![LogicalType::VARCHAR, LogicalType::VARCHAR],
            LogicalKind::Execute { prepared } => prepared.types.clone(),
            LogicalKind::Load(info) if info.load_type == roastedduck_ast::LoadType::CreateRepository => {
                crate::binder::statement::load_types(info)
            }
            LogicalKind::Prepare { .. }
            | LogicalKind::Export(_)
            | LogicalKind::Vacuum(_)
            | LogicalKind::Deallocate { .. }
            | LogicalKind::Set { .. }
            | LogicalKind::Reset { .. }
            | LogicalKind::Connect(_)
            | LogicalKind::Disconnect
            | LogicalKind::Attach(_)
            | LogicalKind::ExternalResource(_)
            | LogicalKind::Detach(_)
            | LogicalKind::Load(_)
            | LogicalKind::UpdateExtensions(_)
            | LogicalKind::AlterDatabase(_)
            | LogicalKind::Transaction { .. }
            | LogicalKind::Pragma { .. }
            | LogicalKind::CreateSecret(_)
            | LogicalKind::Alter(_)
            | LogicalKind::Drop(_) => vec![LogicalType::BOOLEAN],
            LogicalKind::Insert(insert) if insert.return_chunk => insert.table_types(),
            LogicalKind::Delete(delete) if delete.return_chunk => {
                let mut types = table_types(&delete.table);
                types.push(LogicalType::BIGINT);
                types
            }
            LogicalKind::Update(update) if update.capture_old_rows => {
                let mut types = table_types(&update.table);
                types.extend(table_types(&update.table));
                types
            }
            LogicalKind::Update(update) if update.return_chunk => table_types(&update.table),
            LogicalKind::CopyToFile(copy) => copy.return_type.types(),
            LogicalKind::MergeInto(merge) if merge.return_chunk => {
                // The RETURNING input ends with the `merge_action` column.
                let mut types = table_types(&merge.table);
                types.push(LogicalType::VARCHAR);
                types
            }
            LogicalKind::CreateTable(_)
            | LogicalKind::CreateIndex(_)
            | LogicalKind::Create { .. }
            | LogicalKind::Insert(_)
            | LogicalKind::Delete(_)
            | LogicalKind::Update(_)
            | LogicalKind::MergeInto(_) => vec![LogicalType::BIGINT],
        };
    }

    /// Whether the operator outputs as many types as bindings, once the types of its children
    /// are resolved. Collecting the bindings here would walk the tree below every operator.
    fn has_type_per_binding(&self) -> bool {
        match &self.kind {
            LogicalKind::SetOperation { column_count, .. } | LogicalKind::RecursiveCte { column_count, .. } => {
                self.types.len() as u64 == *column_count
            }
            LogicalKind::EmptyResult { bindings, .. } => self.types.len() == bindings.len(),
            // The others derive both from the same lists.
            _ => true,
        }
    }

    /// Resolves the output types of the whole tree, children first (DuckDB's
    /// `ResolveOperatorTypes`).
    pub fn resolve_operator_types(&mut self) -> Result<()> {
        if let LogicalKind::ChunkGet {
            column_ids,
            chunk_types,
            ..
        } = &self.kind
            && column_ids.iter().any(|&id| id >= chunk_types.len() as u64)
        {
            return Err(Error::internal("Materialized scan column index out of bounds"));
        }
        for child in &mut self.children {
            child.resolve_operator_types()?;
        }
        self.resolve_types();
        if !self.has_type_per_binding() {
            return Err(Error::internal(format!(
                "{} has {} types but {} column bindings",
                self.operator_type().name(),
                self.types.len(),
                self.column_bindings().len()
            )));
        }
        Ok(())
    }

    /// Calls `callback` on every expression of this operator (not its children), including
    /// expressions stored outside `expressions` (DuckDB's
    /// `LogicalOperatorVisitor::EnumerateExpressions`).
    pub fn try_for_each_expression_mut<E>(
        &mut self,
        mut callback: impl FnMut(&mut Expression) -> Result<(), E>,
    ) -> Result<(), E> {
        match &mut self.kind {
            LogicalKind::ExpressionGet { expressions, .. } => {
                for row in expressions {
                    for expression in row {
                        callback(expression)?;
                    }
                }
            }
            LogicalKind::Order { orders, .. } | LogicalKind::TopN { orders, .. } => {
                for order in orders {
                    callback(&mut order.expression)?;
                }
            }
            LogicalKind::Distinct {
                distinct_targets,
                order_by,
                ..
            } => {
                for target in distinct_targets {
                    callback(target)?;
                }
                if let Some(order_by) = order_by {
                    for order in &mut order_by.orders {
                        callback(&mut order.expression)?;
                    }
                }
            }
            LogicalKind::ComparisonJoin(join) => {
                for target in &mut join.duplicate_eliminated_columns {
                    callback(target)?;
                }
                for condition in &mut join.conditions {
                    callback(&mut condition.left)?;
                    callback(&mut condition.right)?;
                }
                if let Some(predicate) = &mut join.predicate {
                    callback(predicate)?;
                }
            }
            LogicalKind::AnyJoin { condition, .. } => callback(condition)?,
            LogicalKind::DependentJoin(dependent) => {
                if let Some(condition) = &mut dependent.condition {
                    callback(condition)?;
                }
            }
            LogicalKind::Limit { limit, offset, .. } => {
                for node in [limit, offset] {
                    if let Some(expression) = node.expression_mut() {
                        callback(expression)?;
                    }
                }
            }
            LogicalKind::Aggregate(aggregate) => {
                for group in &mut aggregate.groups {
                    callback(group)?;
                }
            }
            LogicalKind::RecursiveCte {
                key_targets,
                payload_aggregates,
                ..
            } => {
                for target in key_targets.iter_mut().chain(payload_aggregates) {
                    callback(target)?;
                }
            }
            LogicalKind::MergeInto(merge) => {
                for action in merge.actions.values_mut().flatten() {
                    if let Some(condition) = &mut action.condition {
                        callback(condition)?;
                    }
                    for expression in &mut action.expressions {
                        callback(expression)?;
                    }
                }
            }
            _ => {}
        }
        for expression in &mut self.expressions {
            callback(expression)?;
        }
        Ok(())
    }

    pub fn try_for_each_expression<E>(
        &self,
        mut callback: impl FnMut(&Expression) -> Result<(), E>,
    ) -> Result<(), E> {
        match &self.kind {
            LogicalKind::ExpressionGet { expressions, .. } => {
                for row in expressions {
                    for expression in row {
                        callback(expression)?;
                    }
                }
            }
            LogicalKind::Order { orders, .. } | LogicalKind::TopN { orders, .. } => {
                for order in orders {
                    callback(&order.expression)?;
                }
            }
            LogicalKind::Distinct {
                distinct_targets,
                order_by,
                ..
            } => {
                for target in distinct_targets {
                    callback(target)?;
                }
                if let Some(order_by) = order_by {
                    for order in &order_by.orders {
                        callback(&order.expression)?;
                    }
                }
            }
            LogicalKind::ComparisonJoin(join) => {
                for target in &join.duplicate_eliminated_columns {
                    callback(target)?;
                }
                for condition in &join.conditions {
                    callback(&condition.left)?;
                    callback(&condition.right)?;
                }
                if let Some(predicate) = &join.predicate {
                    callback(predicate)?;
                }
            }
            LogicalKind::AnyJoin { condition, .. } => callback(condition)?,
            LogicalKind::DependentJoin(dependent) => {
                if let Some(condition) = &dependent.condition {
                    callback(condition)?;
                }
            }
            LogicalKind::Limit { limit, offset, .. } => {
                for node in [limit, offset] {
                    if let Some(expression) = node.expression() {
                        callback(expression)?;
                    }
                }
            }
            LogicalKind::Aggregate(aggregate) => {
                for group in &aggregate.groups {
                    callback(group)?;
                }
            }
            LogicalKind::RecursiveCte {
                key_targets,
                payload_aggregates,
                ..
            } => {
                for target in key_targets.iter().chain(payload_aggregates) {
                    callback(target)?;
                }
            }
            LogicalKind::MergeInto(merge) => {
                for action in merge.actions.values().flatten() {
                    if let Some(condition) = &action.condition {
                        callback(condition)?;
                    }
                    for expression in &action.expressions {
                        callback(expression)?;
                    }
                }
            }
            _ => {}
        }
        for expression in &self.expressions {
            callback(expression)?;
        }
        Ok(())
    }

    /// Calls `callback` on every expression of this operator, immutably.
    pub fn for_each_expression(&self, mut callback: impl FnMut(&Expression)) {
        let _: Result<(), ()> = self.try_for_each_expression(|expression| {
            callback(expression);
            Ok(())
        });
    }

    /// Calls `callback` on every expression of this operator.
    pub fn for_each_expression_mut(&mut self, mut callback: impl FnMut(&mut Expression)) {
        let _: Result<(), ()> = self.try_for_each_expression_mut(|expression| {
            callback(expression);
            Ok(())
        });
    }
}
