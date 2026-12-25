//! Function definitions (DuckDB's `ScalarFunction`, `FunctionSet`, ...) and casts.
//!
//! A function couples a signature with a vectorised kernel. The binder picks an overload
//! from a [`ScalarFunctionSet`]; the executor calls the kernel once per chunk. Casts are
//! bound the same way through [`cast::CastFunctionSet`].

/// The message a kernel raises for a division by zero; the expression executor replaces it
/// with DuckDB 2.0.1's `ThrowDivisionByZero` text, which names the expression.
pub const DIVISION_BY_ZERO_MARKER: &str = "\u{1}division by zero\u{1}";

/// The error a kernel raises for a division by zero (see [`DIVISION_BY_ZERO_MARKER`]).
pub fn division_by_zero() -> roastedduck_common::Error {
    roastedduck_common::Error::invalid_input(DIVISION_BY_ZERO_MARKER)
}

/// DuckDB 2.0.1's `ThrowDivisionByZero` message for the expression `expression`.
pub fn division_by_zero_message(expression: &str) -> String {
    format!(
        "Division by zero in expression {expression}. Use TRY(...) to return NULL for this expression, or SET \
         error_on_division_by_zero=false to return NULL for all divisions by zero."
    )
}

pub mod aggregate;
pub mod bignum;
pub mod caching_file_system;
pub mod debug_fs;
pub mod cast;
pub mod client;
pub use client::ObjectCache;
pub mod copy;
pub mod extension_entries;
pub mod external_file_cache;
pub mod file_system;
pub mod function_descriptions;
pub mod logging;
pub mod object_store;
pub mod pragma;
pub mod random;
pub mod reservoir;
pub mod registered_files;
mod scalar;
pub mod scan_io;
pub mod verification;
mod table;

pub use aggregate::{
    AggregateCollation, AggregateFunction, AggregateFunctionSet, AggregateOps, AggregateSerialize,
    OwnedStates, StatePtr, UnaryAggregate,
};
pub use client::{
    ClientRequest, ExtensionOption, ExtensionOptionSet, FunctionClient, FunctionScheduler, ScheduledTask,
    SettingInfo, SettingScope, SettingsSource, TaskGroup, TempCatalog, configure_text_renderer,
    text_renderer_config,
};
pub use copy::{CopyFunction, CopyOption, CopyOptionMode};
pub use pragma::{PragmaFunction, PragmaFunctionSet, PragmaType};
pub use scalar::{
    AggregateResolver, AliasName, BindInput, BindLambda, BoundAggregateFunction, CollationHandling,
    DecimalArithmeticBindData, ExpressionWriter, FunctionData, FunctionErrors, FunctionState, LambdaExecutor,
    InvokeBindData, LambdaInput, ListLambdaBindData, Monotonicity, NullHandling, ScalarBind, ScalarFunction,
    ScalarFunctionSet, ScalarKernel, ScalarSerialize, Stability, StatementReturnType, StatsBindData, StructExtractBindData, UnarySpecialization, Variadic,
};
pub use table::{
    BindReuse, FileFilterPushdown, InOutResult, KeywordParameter, ParallelScanGlobal, ParallelScanLocal, ParallelTableScan,
    ScanMetrics,
    PartitionRowGroup, PartitionStatistics, ProjectionExpression, TableFunction, TableFunctionBind, TableFunctionBindInput,
    TableFunctionBindOutput, TableFunctionBindReplace, TableFunctionFilterSupport,
    TableFunctionPartitionInfo, TableFunctionPartitionStats, TableFunctionPushdownFilters,
    TableFunctionReplacement, TableFunctionScan, TableFunctionScanWait, TableFunctionSerialize, TableFunctionSet,
    TableFunctionStatistics, TableFunctionTypePushdown, TableFunctionVirtualColumns, TableInOutFunction,
    TablePartitionInfo, TableScanState, named_parameters_in_map_order,
};
