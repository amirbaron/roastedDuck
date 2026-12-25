//! Observe actual range reads independently of the scan's own instrumentation.
#![allow(clippy::unwrap_used, reason = "Test fixture and synchronization assertions")]

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use roastedduck::{Database, Error, ErrorKind, Result};
use roastedduck_common::ByteString;
use roastedduck_function::registered_files::{FileHandle, FileSystem, Registry};

const FILE: &str = "readqueue://fixture/data.parquet";

#[derive(Debug, Default)]
struct Activity {
    current: usize,
    peak: usize,
    calls: usize,
    expect_overlap: bool,
    fail: bool,
}

#[derive(Debug)]
struct Fixture {
    bytes: Vec<u8>,
    reads: Mutex<Activity>,
    changed: Condvar,
}

#[derive(Debug)]
struct Handle {
    file: Arc<Fixture>,
    scan: bool,
}

impl FileHandle for Handle {
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize> {
        // Only the direct scan handle is tested. Random access to the
        // footer during binding is synchronous and must never wait here.
        if self.scan {
            let mut reads = self.file.reads.lock().unwrap();
            reads.current += 1;
            reads.calls += 1;
            reads.peak = reads.peak.max(reads.current);
            self.file.changed.notify_all();
            if reads.calls == 1 && reads.expect_overlap {
                // Measuring wall-clock speed is unreliable. Require an actual
                // second range request while the first has not yet returned.
                (reads, _) = self
                    .file
                    .changed
                    .wait_timeout_while(reads, Duration::from_secs(3), |active| active.peak < 2)
                    .unwrap();
            }
            reads.current -= 1;
            if reads.fail {
                return Err(Error::new(ErrorKind::Io, "injected range read failure"));
            }
        }
        let start = usize::try_from(offset).unwrap().min(self.file.bytes.len());
        let count = buffer.len().min(self.file.bytes.len() - start);
        buffer[..count].copy_from_slice(&self.file.bytes[start..start + count]);
        Ok(count)
    }

    fn size(&self) -> Result<u64> {
        Ok(self.file.bytes.len() as u64)
    }
    fn modified(&self) -> Result<i64> {
        Ok(0)
    }
    fn flush(&self) -> Result<()> {
        Ok(())
    }
    fn write_at(&self, _: u64, _: &[u8]) -> Result<usize> {
        Err(Error::invalid_input("read-only fixture"))
    }
}

#[derive(Debug)]
struct Provider(Arc<Fixture>);

impl FileSystem for Provider {
    fn name(&self) -> &'static str {
        "readqueue"
    }
    fn handles(&self, path: &[u8]) -> bool {
        path == FILE.as_bytes()
    }
    fn open(&self, _: &[u8], _: bool) -> Result<Arc<dyn FileHandle>> {
        Ok(Arc::new(Handle {
            file: Arc::clone(&self.0),
            scan: false,
        }))
    }
    fn open_read_direct(&self, _: &[u8]) -> Result<Arc<dyn FileHandle>> {
        Ok(Arc::new(Handle {
            file: Arc::clone(&self.0),
            scan: true,
        }))
    }
    fn glob(&self, path: &[u8]) -> Result<Vec<ByteString>> {
        Ok(vec![path.into()])
    }
    fn is_file(&self, path: &[u8]) -> Result<bool> {
        Ok(self.handles(path))
    }
    fn is_dir(&self, _: &[u8]) -> Result<bool> {
        Ok(false)
    }
    fn mkdir(&self, _: &[u8]) -> Result<()> {
        Err(Error::invalid_input("read-only fixture"))
    }
    fn remove(&self, _: &[u8]) -> Result<()> {
        Err(Error::invalid_input("read-only fixture"))
    }
    fn rename(&self, _: &[u8], _: &[u8]) -> Result<()> {
        Err(Error::invalid_input("read-only fixture"))
    }
}

#[test]
fn queued_reads_overlap_propagate_errors_and_drain() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query(
        "SET threads=1; SET async_threads=2; SET enable_external_file_cache=false; SET read_ahead_depth=4",
    )?;
    let path = std::env::temp_dir().join(format!("parquet-read-ahead-{}.parquet", std::process::id()));
    connection.query(format!(
        "COPY (SELECT i FROM range(16384) t(i)) TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 2048, COMPRESSION uncompressed)",
        path.to_string_lossy().replace('\'', "''")
    ))?;
    let bytes = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let parallel = std::thread::available_parallelism().is_ok_and(|n| n.get() >= 2);
    let file = Arc::new(Fixture {
        bytes,
        reads: Mutex::new(Activity {
            expect_overlap: parallel,
            ..Activity::default()
        }),
        changed: Condvar::new(),
    });
    let registry = Registry::initialize(&connection.function_client().object_cache().unwrap());
    registry.register(Arc::new(Provider(Arc::clone(&file))))?;
    let sql = format!("SELECT sum(i) FROM read_parquet('{FILE}')");
    let helpers = roastedduck_common::threads::HELPER_THREADS.used();
    assert_eq!(connection.query(&sql)?.value(0, 0).as_i128(), Some(134_209_536));
    {
        let mut reads = file.reads.lock().unwrap();
        assert_eq!(reads.current, 0);
        assert_eq!(reads.calls, 8);
        assert_eq!(reads.peak, if parallel { 2 } else { 1 });
        reads.fail = true;
    }
    let error = connection.query(&sql).unwrap_err();
    assert!(
        error.to_string().contains("injected range read failure"),
        "{error}"
    );
    assert_eq!(roastedduck_common::threads::HELPER_THREADS.used(), helpers);
    *file.reads.lock().unwrap() = Activity::default();
    let first = connection.query(format!("SELECT i FROM read_parquet('{FILE}') LIMIT 1"))?;
    assert_eq!(first.value(0, 0).as_i64(), Some(0));
    assert_eq!(file.reads.lock().unwrap().current, 0);
    assert_eq!(roastedduck_common::threads::HELPER_THREADS.used(), helpers);

    connection.query("SET read_ahead_depth=0")?;
    *file.reads.lock().unwrap() = Activity::default();
    assert_eq!(connection.query(sql)?.value(0, 0).as_i128(), Some(134_209_536));
    assert_eq!(file.reads.lock().unwrap().peak, 1);
    Ok(())
}
