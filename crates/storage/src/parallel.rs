//! Work a checkpoint divides among the threads of the database (DuckDB's `TaskExecutor`).

use std::sync::{Arc, Mutex, PoisonError};

use roastedduck_common::stack::grow_to;
use roastedduck_common::{Error, Result, profiling};
use roastedduck_function::file_system::{activate_opener, opener};

use crate::data_table::TableIoManager;

/// Calls `work` with every item, each a task on the threads of the database of `io`, and returns
/// the results in the order of the items. A task has a stack of `stack` bytes, and works for the
/// statement this thread runs. Without threads to share the work, the items are worked on one
/// after the other.
pub(crate) fn map_on_tasks<I, T>(
    io: &TableIoManager,
    stack: usize,
    items: Vec<I>,
    work: impl Fn(I) -> Result<T> + Send + Sync + 'static,
) -> Result<Vec<T>>
where
    I: Send + 'static,
    T: Send + 'static,
{
    let scheduler = io
        .scheduler()
        .filter(|scheduler| items.len() > 1 && scheduler.parallelism() > 1);
    let Some(scheduler) = scheduler else {
        return grow_to(stack, || items.into_iter().map(work).collect());
    };
    let results: Arc<Vec<Mutex<Option<T>>>> = Arc::new(items.iter().map(|_| Mutex::new(None)).collect());
    let work = Arc::new(work);
    let (client, metrics) = (opener(), profiling::active_metrics());
    let mut tasks = scheduler.task_group();
    for (index, item) in items.into_iter().enumerate() {
        let (results, work) = (Arc::clone(&results), Arc::clone(&work));
        let (client, metrics) = (client.clone(), metrics.clone());
        tasks.schedule(Box::new(move || {
            let _client = client.map(activate_opener);
            let _metrics = profiling::activate(metrics.as_ref());
            let result = grow_to(stack, || work(item))?;
            *results[index].lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
            Ok(())
        }));
    }
    tasks.work_on_tasks()?;
    results
        .iter()
        .map(|result| {
            result
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .ok_or_else(|| Error::internal("a task of a checkpoint did not finish"))
        })
        .collect()
}
