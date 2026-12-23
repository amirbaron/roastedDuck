//! Parallel query execution (DuckDB's `src/parallel`): the task scheduler, pipelines and
//! meta pipelines, the event graph that orders them, and the per-thread pipeline
//! executor.

mod chunk_cache;
mod cte_delivery;
mod cte_exchange;
mod event;
mod executor;
mod interrupt;
mod meta_pipeline;
mod pipeline;
mod pipeline_executor;
mod progress;
mod task_executor;
mod task_scheduler;

pub(crate) use executor::RecursiveExecution;
pub use executor::{ExecutionStep, Executor, ProgressData, QueryExecution, QueryOptions};
pub use interrupt::InterruptState;
pub(crate) use interrupt::{NextTask, ParkedTasks};
pub use progress::ProgressVerification;
pub use task_executor::TaskExecutor;
pub use task_scheduler::TaskScheduler;
