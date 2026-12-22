//! Push-based, vectorised execution (DuckDB's physical operators, pipelines and executor).
//!
//! A physical plan is split into pipelines at every sink. Each pipeline pulls chunks from
//! its source, pushes them through streaming operators and into its sink. Operators keep
//! their state in typed global (shared) and local (per-thread) state objects.

pub mod aggregate_hashtable;
mod column_data_collection;
mod constraints;
mod context;
mod expression_executor;
pub mod join_hashtable;
mod mark_join;
mod nested_loop_join;
mod operator;
pub mod operators;
pub mod parallel;
mod plan_generator;
mod profiler;
pub mod sample;
pub mod window;

pub use constraints::table_constraints;
pub use context::{ClientEnv, ExecutionContext, QueryClient, default_threads};
pub use expression_executor::{ExpressionExecutor, ScalarEvaluator};
pub use operator::{
    ErasedSink, ErasedSource, SinkState, FinalizeTaskResult, Operator, OperatorPartitionData, OperatorPartitionInfo, OperatorResult, OrderPreservationType,
    PartitionInfo, PhysicalOperator, PhysicalRef, Sink, SinkFinalize, SinkResult, Source, SourceResult,
};
pub use parallel::{
    ExecutionStep, Executor, ProgressData, ProgressVerification, QueryExecution, QueryOptions, TaskExecutor, TaskScheduler,
};
pub use plan_generator::{
    CardinalityEstimates, DelimJoins, ExplainOutput, JoinPlanSettings, PhysicalPlan, PlanContext, create_physical_plan,
    create_physical_plan_with, verify_aggregate_state_layouts, verify_constant_rows,
};
pub use profiler::{ProfileOptions, QueryProfiler, operator_key};
