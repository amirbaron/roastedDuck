//! What a pool does with the requests its workers have not started.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use roastedduck_function::FunctionClient;
use roastedduck_function::scan_io::Pool;

type Task = Box<dyn FnOnce() + Send>;

/// A pool of one worker, busy until the returned sender is used, with three
/// more requests queued behind it. Every finished request counts.
fn busy_pool(client: &Arc<FunctionClient>, finished: &Arc<AtomicUsize>) -> (Pool<Task>, mpsc::Sender<()>) {
    let mut pool = Pool::new(1, "pool-test", |task: Task| {
        task();
        Ok(())
    });
    let (release, gate) = mpsc::channel();
    let (started, running) = mpsc::channel();
    let count = Arc::clone(finished);
    let mut tasks: Vec<Task> = vec![Box::new(move || {
        started.send(()).unwrap();
        gate.recv().unwrap();
        count.fetch_add(1, Ordering::Relaxed);
    })];
    for _ in 0..3 {
        let count = Arc::clone(finished);
        tasks.push(Box::new(move || {
            count.fetch_add(1, Ordering::Relaxed);
        }));
    }
    assert!(pool.schedule(client, tasks, 0).unwrap().scheduled());
    running.recv().unwrap();
    (pool, release)
}

fn release_soon(release: mpsc::Sender<()>) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        release.send(()).unwrap();
    });
}

#[test]
fn drain_runs_queued_requests_of_an_interrupted_query() {
    let client = Arc::new(FunctionClient::default());
    let finished = Arc::default();
    let (pool, release) = busy_pool(&client, &finished);
    client.set_interrupt_flag(Arc::new(AtomicBool::new(true)));
    release_soon(release);
    pool.drain();
    assert_eq!(finished.load(Ordering::Relaxed), 4);
}

#[test]
fn drop_discards_queued_requests() {
    let client = Arc::new(FunctionClient::default());
    let finished = Arc::default();
    let (pool, release) = busy_pool(&client, &finished);
    release_soon(release);
    drop(pool);
    assert_eq!(finished.load(Ordering::Relaxed), 1);
}
