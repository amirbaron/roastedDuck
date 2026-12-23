//! Table functions (DuckDB's `TableFunction`): functions in the FROM clause that produce
//! rows, such as `range(10)` or `read_csv(...)`.
//!
//! Binding a call resolves the overload, evaluates the constant arguments and calls the
//! function's bind callback, which decides the output columns. Execution is attached by
//! the function's implementation through [`TableFunction::scan`].

use std::fmt;
use std::sync::Arc;

use roastedduck_common::Result;
use roastedduck_serde::Serializer;
use roastedduck_types::{DataChunk, LogicalType, Value};

use crate::FunctionData;

/// What a table function's bind callback receives (DuckDB's `TableFunctionBindInput`).
#[derive(Clone, Copy, Debug)]
pub struct TableFunctionBindInput<'a> {
    /// The positional arguments, cast to the overload's argument types.
    pub inputs: &'a [Value],
    /// `name := value` arguments, cast to the declared parameter types.
    pub named_parameters: &'a [(roastedduck_common::ByteString, Value)],
    /// For table-in/table-out functions: the input table's column types and names.
    pub input_table_types: &'a [LogicalType],
    pub input_table_names: &'a [roastedduck_common::ByteString],
    /// The binder's client context (the planner's `ClientContext`), for functions that
    /// read the catalog.
    pub binder: Option<&'a dyn std::any::Any>,
    /// What a client attached to the call it built (DuckDB's `TableFunctionRef::bind_info`).
    pub bind_info: Option<&'a (dyn std::any::Any + Send + Sync)>,
}

/// The columns a table function call produces, and its bind data.
#[derive(Clone, Debug, Default)]
pub struct TableFunctionBindOutput {
    pub return_types: Vec<LogicalType>,
    pub names: Vec<roastedduck_common::ByteString>,
    pub bind_data: Option<Arc<dyn FunctionData>>,
}

/// A table function's bind callback (DuckDB's `table_function_bind_t`).
pub type TableFunctionBind =
    Arc<dyn Fn(&TableFunctionBindInput<'_>) -> Result<TableFunctionBindOutput> + Send + Sync>;

/// What a `bind_replace` callback substitutes for the call: a query the binder parses
/// and binds as a subquery in place of the function (DuckDB returns the parsed
/// `TableRef`; the function library only builds the SQL).
#[derive(Clone, Debug)]
pub struct TableFunctionReplacement {
    /// The SQL of a single SELECT statement.
    pub query: roastedduck_common::ByteString,
    /// The parser error raised when `query` is not a single SELECT statement.
    pub error: String,
}

/// A table function's `bind_replace` callback: `Some` replaces the call by a subquery.
pub type TableFunctionBindReplace<T = TableFunctionReplacement> =
    Arc<dyn Fn(&TableFunctionBindInput<'_>) -> Result<Option<T>> + Send + Sync>;

/// The estimated row count of a call from its bind data (DuckDB's
/// `table_function_cardinality_t`, whose estimate and maximum are the same here).
pub type TableFunctionCardinality = Arc<dyn Fn(Option<&dyn FunctionData>) -> Option<u64> + Send + Sync>;

/// Produces the function's rows: called repeatedly with the bind data and the projected
/// column ids, it fills the chunk (all of the function's columns, at most
/// `STANDARD_VECTOR_SIZE` rows) and returns whether more rows may follow (a
/// single-threaded `table_function_t`).
pub type TableFunctionScan = Arc<
    dyn Fn(Option<&dyn FunctionData>, &[u64], &mut TableScanState, &mut DataChunk) -> Result<bool>
        + Send
        + Sync,
>;

/// The operation requested on a physical column. A cast is distinct
/// from a user-defined scalar with the same name.
#[derive(Clone, Copy, Debug)]
pub enum ProjectionExpression<'a> {
    Scalar(&'a [u8]),
    Cast { try_cast: bool },
}

/// Ask a reader to replace a physical input column with the result of
/// a unary function. None keeps both the original scan and expression.
pub type ProjectionExpressionPushdown = Arc<
    dyn Fn(&dyn FunctionData, usize, ProjectionExpression<'_>, &LogicalType) -> Option<Arc<dyn FunctionData>>
        + Send
        + Sync,
>;

/// Makes the function produce other types for some of its columns (DuckDB's
/// `table_function_type_pushdown_t`): the bind data with column index -> type applied.
pub type TableFunctionTypePushdown =
    Arc<dyn Fn(&dyn FunctionData, &[(usize, LogicalType)]) -> Result<Arc<dyn FunctionData>> + Send + Sync>;

/// Applies pushed-down table filters (`roastedduck_storage::TableFilterSet`, keyed by the
/// position of the filtered column in the scan's column ids, passed as `Any`) to a table
/// function's bind data: the scan of the returned bind data only produces rows passing
/// the filters, so the planner drops the filters themselves.
pub type TableFunctionPushdownFilters =
    Arc<dyn Fn(&dyn FunctionData, &[u64], &dyn std::any::Any) -> Result<Arc<dyn FunctionData>> + Send + Sync>;

/// Whether a table function can faithfully apply a filter to an original column.
/// The erased filter is the storage layer's `TableFilter`, avoiding a dependency cycle.
pub type TableFunctionFilterSupport =
    Arc<dyn Fn(&dyn FunctionData, usize, &dyn std::any::Any) -> bool + Send + Sync>;

pub type TableFunctionPrepareModify =
    Arc<dyn Fn(&dyn FunctionData) -> Result<Arc<dyn FunctionData>> + Send + Sync>;

/// The virtual columns of a call (DuckDB's `table_function_get_virtual_columns_t`):
/// `(column id, name, type)` for columns such as `filename` that can be selected by name
/// without being part of the function's columns.
pub type TableFunctionVirtualColumns = Arc<
    dyn Fn(Option<&dyn FunctionData>) -> Vec<(u64, roastedduck_common::ByteString, LogicalType)>
        + Send
        + Sync,
>;

/// The statistics of column `column` of a call (DuckDB's `table_statistics_t`):
/// `roastedduck_storage::statistics::BaseStatistics`, boxed as `Any`. An error (e.g. corrupt
/// statistics in a file) fails the query, as the exception thrown by C++'s callback does.
pub type TableFunctionStatistics =
    Arc<dyn Fn(Option<&dyn FunctionData>, u64) -> Result<Option<Box<dyn std::any::Any + Send>>> + Send + Sync>;

/// The statistics of one partition (row group) of a table function's data, for
/// statistics-based query answering (DuckDB's `PartitionRowGroup`).
pub trait PartitionRowGroup: Send + Sync + fmt::Debug {
    /// The statistics of column `column` (`roastedduck_storage::statistics::BaseStatistics`,
    /// boxed as `Any`), if known.
    fn column_statistics(&self, column: u64) -> Option<Box<dyn std::any::Any + Send>>;
    /// Whether the min/max of these statistics are values of the column, not bounds.
    fn min_max_is_exact(&self, column: u64) -> bool;
}

/// A partition of a table function's data (DuckDB's `PartitionStatistics`).
#[derive(Clone, Debug)]
pub struct PartitionStatistics {
    pub count: u64,
    /// Whether `count` is exact.
    pub exact: bool,
    pub row_group: Option<Arc<dyn PartitionRowGroup>>,
}

/// The partitions of a call (DuckDB's `table_function_get_partition_stats_t`); empty when
/// unknown.
pub type TableFunctionPartitionStats =
    Arc<dyn Fn(Option<&dyn FunctionData>) -> Vec<PartitionStatistics> + Send + Sync>;

/// How a call's data is partitioned on a set of columns (DuckDB's `TablePartitionInfo`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TablePartitionInfo {
    /// The data is not partitioned by the given set of columns.
    NotPartitioned,
    /// Each partition has exactly one unique value of the columns (e.g. bounds
    /// `[1,1][2,2][3,3]`).
    SingleValuePartitions,
}

/// How a call's data is partitioned on its columns `partition_ids` (DuckDB's
/// `table_function_get_partition_info_t`).
pub type TableFunctionPartitionInfo =
    Arc<dyn Fn(Option<&dyn FunctionData>, &[u64]) -> TablePartitionInfo + Send + Sync>;

/// Offers the filters above a scan, a `Vec` of the planner's `Expression`, to the function, which
/// takes out those it applies itself (DuckDB's `table_function_pushdown_complex_filter_t`). The
/// slice has the scanned columns, which column references give the positions of. The result is the
/// bind data that applies the filters taken, if any. The optimizer may ask more than once, each
/// time with the filters still in the plan.
pub type TableFunctionPushdownComplexFilter = Arc<
    dyn Fn(&dyn FunctionData, &[u64], &mut dyn std::any::Any) -> Result<Option<Arc<dyn FunctionData>>>
        + Send
        + Sync,
>;

/// Filter pushdown into the file list of a multi-file scan whose paths determine column
/// values: hive partitions and the `filename` column (DuckDB's `pushdown_complex_filter`
/// of `MultiFileFunction`, `MultiFileList::ComplexFilterPushdown`).
#[derive(Clone)]
#[allow(clippy::type_complexity, reason = "callback signatures")]
pub struct FileFilterPushdown {
    /// The scanned files, if their paths determine any column (`hive_partitioning` or
    /// `filename` is set).
    pub files: Arc<dyn Fn(&dyn FunctionData) -> Option<Vec<roastedduck_common::ByteString>> + Send + Sync>,
    /// The value at the bound source index (before SQL aliases) in the file at `path`, if the
    /// path determines it (`GetKnownColumnValues` + `HivePartitioning::GetValue`).
    pub known_value: Arc<
        dyn Fn(&dyn FunctionData, &[u8], usize, &LogicalType) -> Result<Option<roastedduck_types::Value>>
            + Send
            + Sync,
    >,
    /// The bind data scanning only the files at positions `keep` of `files`.
    pub with_files: Arc<dyn Fn(&dyn FunctionData, &[usize]) -> Result<Arc<dyn FunctionData>> + Send + Sync>,
}

impl fmt::Debug for FileFilterPushdown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileFilterPushdown").finish_non_exhaustive()
    }
}

/// The (virtual) columns that identify a row of a call (`table_function_get_row_id_columns`).
pub type TableFunctionRowIdColumns = Arc<dyn Fn(Option<&dyn FunctionData>) -> Vec<u64> + Send + Sync>;

/// The shared state of a parallel table function scan.
pub type ParallelScanGlobal = Arc<dyn std::any::Any + Send + Sync>;
/// The state of one thread of a parallel table function scan.
pub type ParallelScanLocal = Box<dyn std::any::Any + Send>;

/// A table function that several threads scan at once, each with its own local state
/// (DuckDB's `init_global` / `init_local` and a `function` that runs on many threads).
#[derive(Clone)]
#[allow(clippy::type_complexity, reason = "callback signatures")]
pub struct ParallelTableScan {
    /// The shared state of a scan of `column_ids`; `column_indexes` are the same columns
    /// with the fields read of nested ones, and the logger is the scan operator's, if the
    /// query logs it (DuckDB's `TableFunctionInitInput` with its `op`).
    pub init_global: Arc<
        dyn Fn(
                Option<&dyn FunctionData>,
                &[u64],
                &[roastedduck_types::ColumnIndex],
                Option<&crate::logging::OperatorLogger>,
            ) -> Result<ParallelScanGlobal>
            + Send
            + Sync,
    >,
    /// The state of a new thread.
    pub init_local: Arc<dyn Fn(&ParallelScanGlobal) -> Result<ParallelScanLocal> + Send + Sync>,
    /// Fills the next chunk of this thread; `false` once the thread has no more work.
    pub scan: Arc<
        dyn Fn(
                Option<&dyn FunctionData>,
                &[u64],
                &ParallelScanGlobal,
                &mut ParallelScanLocal,
                &mut DataChunk,
            ) -> Result<bool>
            + Send
            + Sync,
    >,
    /// How many threads can usefully scan (`MaxThreads`).
    pub max_threads: Arc<dyn Fn(&ParallelScanGlobal) -> usize + Send + Sync>,
    /// The batch index of the chunk the thread produced last, increasing in the
    /// function's row order (`GetPartitionData`).
    pub batch_index: Arc<dyn Fn(&ParallelScanGlobal, &ParallelScanLocal) -> u64 + Send + Sync>,
    /// The values of the scanned columns at positions `partition_columns` of the column
    /// ids in the chunk the thread produced last, on which the function reports single
    /// value partitions (the partition data of `GetPartitionData`).
    pub partition_data: Option<
        Arc<dyn Fn(&ParallelScanGlobal, &ParallelScanLocal, &[u64]) -> Result<Vec<Value>> + Send + Sync>,
    >,
    /// What `EXPLAIN ANALYZE` shows about the finished scan (`dynamic_to_string`).
    pub dynamic_to_string: Option<
        Arc<
            dyn Fn(
                    Option<&dyn FunctionData>,
                    &ParallelScanGlobal,
                ) -> Vec<(roastedduck_common::ByteString, roastedduck_common::ByteString)>
                + Send
                + Sync,
        >,
    >,
    /// What the thread read so far (`get_metrics`).
    pub metrics: Option<Arc<dyn Fn(&ParallelScanGlobal, &ParallelScanLocal) -> ScanMetrics + Send + Sync>>,
}

/// What a thread's table scan read (the scan metrics of DuckDB's `OperatorMetrics`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanMetrics {
    /// `operator.rows_scanned`: the rows read before filters.
    pub rows_scanned: u64,
    /// `operator.row_groups_scanned`.
    pub row_groups_scanned: u64,
    /// `operator.total_row_groups_to_scan`: the row groups of the table or files opened so
    /// far, whichever thread scans them.
    pub total_row_groups_to_scan: u64,
    /// `operator.bytes_scanned`: the stored bytes scanned, if the function counts them.
    pub bytes_scanned: Option<u64>,
}

impl fmt::Debug for ParallelTableScan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParallelTableScan").finish_non_exhaustive()
    }
}

/// What a [`TableInOutFunction`] call did with its input (DuckDB's `OperatorResultType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InOutResult {
    /// The input chunk is consumed: call again with the next one.
    NeedMoreInput,
    /// Call again with the same input for more output.
    HaveMoreOutput,
    /// No more output, whatever the input.
    Finished,
}

/// A table-in/table-out function (DuckDB's `table_in_out_function_t`): turns the rows of
/// `input` (one column per argument) into rows of the function's columns, at most
/// `STANDARD_VECTOR_SIZE` per call, keeping its progress in the state.
pub type TableInOutFunction = Arc<
    dyn Fn(Option<&dyn FunctionData>, &mut TableScanState, &DataChunk, &mut DataChunk) -> Result<InOutResult>
        + Send
        + Sync,
>;

/// Execution details reported by a first-party streaming table function.
pub type TableInOutExplain = Arc<
    dyn Fn(&TableScanState) -> Vec<(roastedduck_common::ByteString, roastedduck_common::ByteString)>
        + Send
        + Sync,
>;

/// Static plan attributes supplied by a compiled-in table function's real bind
/// data (DuckDB's `table_function_to_string_t`). Runtime modes stay in the scan's
/// dynamic explain callbacks.
pub type TableFunctionStaticExplain = Arc<
    dyn Fn(Option<&dyn FunctionData>) -> Vec<(roastedduck_common::ByteString, roastedduck_common::ByteString)>
        + Send
        + Sync,
>;

/// The attributes of a scan that finished with the given state (DuckDB's
/// `table_function_dynamic_to_string_t`).
pub type TableFunctionDynamicToString = Arc<
    dyn Fn(
            Option<&dyn FunctionData>,
            &TableScanState,
        ) -> Vec<(roastedduck_common::ByteString, roastedduck_common::ByteString)>
        + Send
        + Sync,
>;

/// Per-scan state of a [`TableFunctionScan`] (cursor position and similar).
#[derive(Debug, Default)]
pub struct TableScanState {
    /// Completed and total work for functions that report progress.
    /// A timestamp range measures elapsed time, other scans use rows or chunks.
    pub progress: Option<(u64, u64)>,
    pub position: u64,
    pub local: Option<Box<dyn std::any::Any + Send>>,
    /// The columns an in-out function produces, virtual ones included
    /// (`TableFunctionInitInput::column_ids`); empty for all of its columns.
    pub column_ids: Vec<u64>,
}

/// Named parameters (or their values) in the iteration order of DuckDB's
/// `named_parameter_type_map_t` / `named_parameter_map_t` (a `case_insensitive_map_t`
/// filled in the given order), which `Function::CallToString`, `duckdb_functions()` and
/// serialized plans list them in.
pub fn named_parameters_in_map_order<T, K: AsRef<[u8]>>(
    named_parameters: &[(K, T)],
) -> impl Iterator<Item = &(K, T)> {
    let mut map = roastedduck_common::platform_order::UnorderedOrder::default();
    for (index, (name, _)) in named_parameters.iter().enumerate() {
        map.insert(roastedduck_common::libcxx::ci_hash(name), index, |a, b| {
            named_parameters[*a]
                .0
                .as_ref()
                .eq_ignore_ascii_case(named_parameters[*b].0.as_ref())
        });
    }
    let indices: Vec<usize> = map.order().into_iter().map(|node| map.keys()[node]).collect();
    indices.into_iter().map(|index| &named_parameters[index])
}

/// A parameter that a call can only pass by name (DuckDB's
/// `FunctionParameterKind::KEYWORD_ONLY`).
#[derive(Debug, Clone)]
pub struct KeywordParameter {
    pub name: &'static str,
    pub ty: LogicalType,
    /// The value for calls that leave it out; a parameter without one is required.
    pub default: Option<Value>,
}

/// Whether the executions of a prepared statement use what binding a call returned when the
/// statement was prepared, if DuckDB would run the prepared plan.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BindReuse {
    /// Every execution binds the call again: that only looks.
    #[default]
    Never,
    /// The bind already runs what the scan returns (`quack_query`), for one execution.
    Once,
    /// Every execution does (`postgres_query`), unless the bind data says that it reads tables of
    /// a database: DuckDB binds again then, as they can have changed.
    Always,
}

/// One overload of a table function.
#[derive(Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "DuckDB's TableFunction capability flags"
)]
pub struct TableFunction {
    pub name: Arc<str>,
    pub arguments: Vec<LogicalType>,
    /// The values of the last `arguments`, for calls that leave them out.
    pub trailing_defaults: Vec<Value>,
    /// The parameters that a call can only pass by name.
    pub keyword_only: Vec<KeywordParameter>,
    /// Type of any additional trailing arguments, for variadic functions.
    pub varargs: Option<LogicalType>,
    /// The options a call can pass as `name := value`, and their types (DuckDB's
    /// `TypedKwargs`).
    pub named_parameters: Vec<(String, LogicalType)>,
    /// A single result column takes the alias of the call, as in PostgreSQL (DuckDB's
    /// `TableFunctionReturnType::SET_RETURNING_FUNCTION`).
    pub set_returning: bool,
    pub bind: Option<TableFunctionBind>,
    /// Replaces the call by a subquery before `bind` (DuckDB's `bind_replace`).
    pub bind_replace: Option<TableFunctionBindReplace>,
    /// A function that already has a parsed SELECT can preserve source locations,
    /// identifiers and expression types without formatting and reparsing SQL.
    pub bind_replace_select: Option<TableFunctionBindReplace<roastedduck_ast::SelectStatement>>,
    pub scan: Option<TableFunctionScan>,
    /// Whether repeated scans with this bind data return the same rows.
    /// Unknown functions must be evaluated again during recursion.
    pub is_repeatable: Option<fn(Option<&dyn FunctionData>) -> bool>,
    /// Whether the scan can produce only the requested columns.
    pub projection_pushdown: bool,
    /// Whether a scan can return an extracted field as a column on its own.
    pub supports_pushdown_extract: Option<fn(&dyn FunctionData, u64) -> bool>,
    /// Whether the scan can apply filters itself.
    pub filter_pushdown: bool,
    /// Whether the scan can leave out columns read only for its filters (DuckDB's
    /// `filter_prune`).
    pub filter_prune: bool,
    /// Whether this is a table-in/table-out function (DuckDB's `in_out_function`):
    /// constant arguments form its input row, and every output column is scanned.
    pub in_out: bool,
    /// Reads columns directly as the types an INSERT needs (`type_pushdown`).
    pub type_pushdown: Option<TableFunctionTypePushdown>,
    pub projection_expression_pushdown: Option<ProjectionExpressionPushdown>,
    /// The table-in/table-out form (DuckDB's `in_out_function`): used when the arguments
    /// are not constants (e.g. LATERAL column references); they are then bound as a
    /// subquery whose rows are the function's input, and `bind` sees their types in
    /// `input_table_types` instead of `inputs`.
    pub in_out_function: Option<TableInOutFunction>,
    /// Runtime execution details for first-party table-in/table-out operators.
    #[doc(hidden)]
    pub in_out_explain: Option<TableInOutExplain>,
    /// Static plan attributes from actual bound table/index metadata.
    #[doc(hidden)]
    pub static_explain: Option<TableFunctionStaticExplain>,
    /// What `EXPLAIN ANALYZE` shows about a finished `scan` (`dynamic_to_string`).
    pub dynamic_to_string: Option<TableFunctionDynamicToString>,
    /// The estimated row count of a call (`cardinality`).
    pub cardinality: Option<TableFunctionCardinality>,
    /// Whether a call never returns more rows than `cardinality` says.
    pub cardinality_is_maximum: bool,
    /// Whether the function has DuckDB's empty virtual column (`COLUMN_IDENTIFIER_EMPTY`,
    /// which the multi-file readers provide): a scan needing no column reads it.
    pub empty_column: bool,
    /// Hands the filters pushed into the scan to the function (DuckDB's table filters of
    /// a `filter_pushdown` function): returns the bind data that applies them.
    pub pushdown_filters: Option<TableFunctionPushdownFilters>,
    pub filter_support: Option<TableFunctionFilterSupport>,
    /// Prepare a scan used as input to a provider mutation. Internal storage adapters
    /// can require materialization and enable physical row identifiers here. This
    /// runs during physical planning even when optimizer extensions are disabled.
    #[doc(hidden)]
    pub prepare_modify: Option<TableFunctionPrepareModify>,
    /// The function's virtual columns (`get_virtual_columns`).
    pub get_virtual_columns: Option<TableFunctionVirtualColumns>,
    /// Column statistics (`statistics`).
    pub statistics: Option<TableFunctionStatistics>,
    /// Partition statistics (`get_partition_stats`).
    pub get_partition_stats: Option<TableFunctionPartitionStats>,
    /// How the data is partitioned on some of its columns (`get_partition_info`).
    pub get_partition_info: Option<TableFunctionPartitionInfo>,
    /// A scan by several threads at once; used instead of `scan` when set.
    pub parallel_scan: Option<ParallelTableScan>,
    /// For a `parallel_scan` whose rows come from a peer: how a thread waits for them.
    pub scan_wait: Option<TableFunctionScanWait>,
    /// Whether the rows of a scan with this bind data come in no particular order (DuckDB's
    /// `order_preservation_type` as a bind sets it); otherwise they keep their order.
    pub is_unordered: Option<fn(Option<&dyn FunctionData>) -> bool>,
    /// Offers whole filter expressions to the function (`pushdown_complex_filter`).
    pub pushdown_complex_filter: Option<TableFunctionPushdownComplexFilter>,
    /// Filter pushdown into the scanned files (`pushdown_complex_filter`).
    pub file_filter_pushdown: Option<FileFilterPushdown>,
    /// The (virtual) columns that identify a row, for late materialization
    /// (`late_materialization` + `get_row_id_columns`).
    pub get_row_id_columns: Option<TableFunctionRowIdColumns>,
    /// Whether the scan fills one output column per scanned column id, in order
    /// (DuckDB's scan contract), instead of all of the function's columns.
    pub projected_output: bool,
    /// The catalog and schema of the function's catalog entry (DuckDB's `catalog_name`
    /// and `schema_name`); empty for a function not taken from a catalog.
    pub catalog_name: Arc<[u8]>,
    pub schema_name: Arc<[u8]>,
    /// Whether the planner can round-trip this scan and expose it through
    /// `json_serialize_plan`. A legacy wire reader does not imply support.
    pub verify_serialization: bool,
    /// For how many executions a prepared statement binds the call once.
    pub bind_reuse: BindReuse,
    /// Writes the bind data, so that a serialized plan can bind the function again
    /// (DuckDB's `serialize` callback); without it a plan holds the call's arguments.
    pub serialize: Option<TableFunctionSerialize>,
    /// Restores the specific file list and options retained by a serialized scan.
    pub deserialize: Option<TableFunctionDeserialize>,
}

/// See [`TableFunction::scan_wait`] (a scan's `AsyncResultType::BLOCKED`). Called after the
/// thread's scan had no rows to give: returns `true` if it left the callback to be called
/// once the thread has something to do, `false` if there already is.
pub type TableFunctionScanWait =
    Arc<dyn Fn(&ParallelScanGlobal, &ParallelScanLocal, Box<dyn FnOnce() + Send>) -> bool + Send + Sync>;

pub type TableFunctionDeserialize =
    fn(&mut dyn roastedduck_serde::Deserializer, &dyn std::any::Any) -> Result<TableFunctionBindOutput>;

/// See [`TableFunction::serialize`] (DuckDB's `table_function_serialize_t`).
pub type TableFunctionSerialize =
    Arc<dyn Fn(&mut dyn Serializer, Option<&dyn FunctionData>, &TableFunction) -> Result<()> + Send + Sync>;

impl TableFunction {
    pub fn new(name: impl Into<Arc<str>>, arguments: Vec<LogicalType>) -> Self {
        Self {
            name: name.into(),
            arguments,
            trailing_defaults: Vec::new(),
            keyword_only: Vec::new(),
            varargs: None,
            named_parameters: Vec::new(),
            set_returning: false,
            bind: None,
            bind_replace: None,
            bind_replace_select: None,
            scan: None,
            is_repeatable: None,
            projection_pushdown: false,
            supports_pushdown_extract: None,
            filter_pushdown: false,
            filter_prune: false,
            in_out: false,
            type_pushdown: None,
            projection_expression_pushdown: None,
            in_out_function: None,
            in_out_explain: None,
            static_explain: None,
            dynamic_to_string: None,
            cardinality: None,
            cardinality_is_maximum: false,
            empty_column: false,
            pushdown_filters: None,
            filter_support: None,
            prepare_modify: None,
            get_virtual_columns: None,
            statistics: None,
            get_partition_stats: None,
            get_partition_info: None,
            parallel_scan: None,
            scan_wait: None,
            is_unordered: None,
            pushdown_complex_filter: None,
            file_filter_pushdown: None,
            get_row_id_columns: None,
            projected_output: false,
            catalog_name: Arc::from(b"".as_slice()),
            schema_name: Arc::from(b"".as_slice()),
            verify_serialization: true,
            bind_reuse: BindReuse::Never,
            serialize: None,
            deserialize: None,
        }
    }

    /// Sets the catalog and schema of the function's catalog entry (see
    /// [`TableFunction::catalog_name`]).
    pub fn set_catalog_entry(&mut self, catalog: &Arc<[u8]>, schema: &Arc<[u8]>) {
        self.catalog_name = Arc::clone(catalog);
        self.schema_name = Arc::clone(schema);
    }

    /// Sets the table-in/table-out callback.
    #[must_use]
    pub fn with_in_out(
        mut self,
        function: impl Fn(
            Option<&dyn FunctionData>,
            &mut TableScanState,
            &DataChunk,
            &mut DataChunk,
        ) -> Result<InOutResult>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.in_out_function = Some(Arc::new(function));
        self
    }

    /// Sets the cardinality callback.
    #[must_use]
    pub fn with_cardinality(
        mut self,
        cardinality: impl Fn(Option<&dyn FunctionData>) -> Option<u64> + Send + Sync + 'static,
    ) -> Self {
        self.cardinality = Some(Arc::new(cardinality));
        self
    }

    /// Sets the cardinality callback of a function that knows how many rows it returns.
    #[must_use]
    pub fn with_exact_cardinality(
        mut self,
        cardinality: impl Fn(Option<&dyn FunctionData>) -> Option<u64> + Send + Sync + 'static,
    ) -> Self {
        self.cardinality_is_maximum = true;
        self.with_cardinality(cardinality)
    }

    /// Sets the scan callback.
    #[must_use]
    pub fn with_scan(
        mut self,
        scan: impl Fn(Option<&dyn FunctionData>, &[u64], &mut TableScanState, &mut DataChunk) -> Result<bool>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.scan = Some(Arc::new(scan));
        self
    }

    /// Sets the bind callback.
    #[must_use]
    pub fn with_bind(
        mut self,
        bind: impl Fn(&TableFunctionBindInput<'_>) -> Result<TableFunctionBindOutput> + Send + Sync + 'static,
    ) -> Self {
        self.bind = Some(Arc::new(bind));
        self
    }
}

impl fmt::Debug for TableFunction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TableFunction")
            .field("name", &self.name)
            .field("arguments", &self.arguments)
            .field("varargs", &self.varargs)
            .field("named_parameters", &self.named_parameters)
            .finish_non_exhaustive()
    }
}

/// All overloads of a table function.
#[derive(Clone, Debug)]
pub struct TableFunctionSet {
    pub name: Arc<str>,
    pub functions: Vec<TableFunction>,
}

impl TableFunctionSet {
    pub fn new(name: impl Into<Arc<str>>) -> Self {
        Self {
            name: name.into(),
            functions: Vec::new(),
        }
    }

    pub fn add(&mut self, function: TableFunction) {
        self.functions.push(function);
    }

    /// Adds the overloads of `new_functions` (DuckDB's `FunctionSet::MergeFunctionSet`
    /// without override): fails, leaving the set unchanged and returning `false`, if one
    /// has the same arguments and varargs as an existing overload (`TableFunction::Equal`).
    pub fn merge_function_set(&mut self, new_functions: Self) -> bool {
        if new_functions.functions.iter().any(|function| {
            self.functions.iter().any(|existing| {
                existing.arguments == function.arguments && existing.varargs == function.varargs
            })
        }) {
            return false;
        }
        self.functions.extend(new_functions.functions);
        true
    }
}
