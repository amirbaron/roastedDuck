//! The TPC-H and TPC-DS generators run as tasks on the database's scheduler (DuckDB's
//! `TaskExecutor`), so they start no thread of their own: while they generate, the process
//! has no more threads than the scheduler's workers and the threads it had before.
//!
//! This file holds one test, so no other test of its binary starts threads meanwhile.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use roastedduck::Database;
use roastedduck_common::threads::process_thread_count;

/// Runs `sql` on `connection` and returns the most threads the process had meanwhile.
fn peak_threads(connection: &mut roastedduck::Connection, sql: &str) -> usize {
    let done = Arc::new(AtomicBool::new(false));
    let peak = Arc::new(AtomicUsize::new(0));
    // The sampler is one thread more than the generation's.
    let sampler = {
        let (done, peak) = (Arc::clone(&done), Arc::clone(&peak));
        std::thread::spawn(move || {
            while !done.load(Ordering::Acquire) {
                peak.fetch_max(process_thread_count().unwrap(), Ordering::AcqRel);
                std::thread::yield_now();
            }
        })
    };
    connection.query(sql).unwrap();
    done.store(true, Ordering::Release);
    sampler.join().unwrap();
    peak.load(Ordering::Acquire) - 1
}

#[test]
fn the_generators_start_no_threads() {
    if process_thread_count().is_none() {
        return;
    }
    let database = Database::open_in_memory().unwrap();
    database.load_extension("tpch").unwrap();
    database.load_extension("tpcds").unwrap();
    let mut connection = database.connect().unwrap();
    // Eight threads: seven workers, started by the first query.
    connection.query("SET threads = 8").unwrap();
    connection.query("SELECT count(*) FROM range(1000000)").unwrap();
    let before = process_thread_count().unwrap();

    // dsdgen's tables are generated as 19 jobs in parallel; dbgen at SF 0.1 as one part.
    let dsdgen = peak_threads(&mut connection, "CALL dsdgen(sf = 0.01)");
    // Both benchmarks have a `customer` table.
    let dbgen = peak_threads(&mut connection, "CALL dbgen(sf = 0.1, suffix = '_h')");
    assert!(dsdgen <= before, "dsdgen ran {dsdgen} threads, {before} before");
    assert!(dbgen <= before, "dbgen ran {dbgen} threads, {before} before");
    let count = connection.query("SELECT count(*) FROM lineitem_h").unwrap();
    assert_eq!(count.value(0, 0).to_varchar().unwrap(), "600572");
}
