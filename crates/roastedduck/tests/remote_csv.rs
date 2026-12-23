//! Remote files: which requests a query over a CSV file or an attached database sends, seen
//! from the file system, and when the external file cache serves their data again.
#![allow(clippy::unwrap_used, reason = "Test fixture and synchronization assertions")]

use std::io::Write as _;
use std::sync::{Arc, Condvar, Mutex, PoisonError, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use roastedduck::{Config, Connection, Database, Error, ErrorKind, Result};
use roastedduck_common::ByteString;
use roastedduck_common::threads::HELPER_THREADS;
use roastedduck_function::external_file_cache::Freshness;
use roastedduck_function::registered_files::{FileHandle, FileSystem, Registry};

const ROWS: u64 = 800_000;
const BLOCK: usize = 2 << 20;

#[derive(Debug, Default)]
struct Activity {
    current: usize,
    peak: usize,
    /// Offset and length of every read.
    reads: Vec<(u64, usize)>,
    /// The first read waits for a second one.
    expect_overlap: bool,
    fail: bool,
}

/// What the server says about the file to those who open it.
#[derive(Clone, Copy, Debug)]
struct Version {
    tag: &'static str,
    freshness: Option<Freshness>,
}

#[derive(Debug)]
struct Fixture {
    path: String,
    bytes: Vec<u8>,
    version: Mutex<Version>,
    activity: Mutex<Activity>,
    changed: Condvar,
}

impl Fixture {
    fn register(connection: &Connection, name: &str, bytes: Vec<u8>) -> Result<Arc<Self>> {
        let file = Arc::new(Self {
            path: format!("hf://fixture/{name}"),
            bytes,
            version: Mutex::new(Version {
                tag: "version",
                freshness: None,
            }),
            activity: Mutex::default(),
            changed: Condvar::new(),
        });
        Registry::initialize(&connection.function_client().object_cache().unwrap())
            .register(Arc::new(Provider(Arc::clone(&file))))?;
        Ok(file)
    }

    fn expect(&self, activity: Activity) {
        *self.activity.lock().unwrap() = activity;
    }

    fn serve(&self, tag: &'static str, freshness: Option<Freshness>) {
        *self.version.lock().unwrap() = Version { tag, freshness };
    }

    fn taken(&self) -> Activity {
        std::mem::take(&mut *self.activity.lock().unwrap())
    }
}

#[derive(Debug)]
struct Handle(Arc<Fixture>, Version);

impl FileHandle for Handle {
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize> {
        let mut activity = self.0.activity.lock().unwrap();
        activity.current += 1;
        activity.peak = activity.peak.max(activity.current);
        activity.reads.push((offset, buffer.len()));
        self.0.changed.notify_all();
        if activity.reads.len() == 1 && activity.expect_overlap {
            (activity, _) = self
                .0
                .changed
                .wait_timeout_while(activity, Duration::from_secs(3), |active| active.peak < 2)
                .unwrap();
        }
        activity.current -= 1;
        if activity.fail {
            return Err(Error::new(ErrorKind::Io, "injected read failure"));
        }
        let start = usize::try_from(offset).unwrap();
        buffer.copy_from_slice(&self.0.bytes[start..start + buffer.len()]);
        Ok(buffer.len())
    }
    fn size(&self) -> Result<u64> {
        Ok(self.0.bytes.len() as u64)
    }
    fn modified(&self) -> Result<i64> {
        Ok(0)
    }
    fn version_tag(&self) -> Result<String> {
        Ok(self.1.tag.into())
    }
    fn freshness(&self) -> Option<Freshness> {
        self.1.freshness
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
        "remote-csv-fixture"
    }
    fn is_remote(&self) -> bool {
        true
    }
    fn handles(&self, path: &[u8]) -> bool {
        path == self.0.path.as_bytes()
    }
    fn open(&self, _: &[u8], _: bool) -> Result<Arc<dyn FileHandle>> {
        Ok(Arc::new(Handle(
            Arc::clone(&self.0),
            *self.0.version.lock().unwrap(),
        )))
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

/// About 7 MB: four blocks of the file cache.
fn csv() -> Vec<u8> {
    let mut text = b"i\n".to_vec();
    for i in 0..ROWS {
        writeln!(text, "{}", i + 10_000_000).unwrap();
    }
    text
}

fn sum(connection: &mut Connection, file: &Fixture) -> Result<()> {
    let result = connection.query(format!(
        "SELECT count(*), sum(i - 10000000) FROM read_csv('{}')",
        file.path
    ))?;
    assert_eq!(result.value(0, 0).as_i64(), Some(ROWS as i64));
    assert_eq!(
        result.value(1, 0).as_i128(),
        Some(i128::from(ROWS * (ROWS - 1) / 2))
    );
    Ok(())
}

/// The count of helper threads is one for the process: the tests that check it run alone.
static HELPERS: RwLock<()> = RwLock::new(());

fn connect() -> Result<Connection> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query("SET threads=1; SET async_threads=4; SET autoload_known_extensions=false")?;
    Ok(connection)
}

/// The blocks that cover the file, each read once.
fn blocks(length: usize) -> Vec<(u64, usize)> {
    (0..length)
        .step_by(BLOCK)
        .map(|start| (start as u64, BLOCK.min(length - start)))
        .collect()
}

#[test]
fn blocks_are_fetched_in_parallel_and_kept() -> Result<()> {
    let _helpers = HELPERS.write().unwrap_or_else(PoisonError::into_inner);
    let mut connection = connect()?;
    let file = Fixture::register(&connection, "plain.csv", csv())?;
    let helpers = HELPER_THREADS.used();
    for cached in [true, false] {
        connection.query(format!("SET enable_external_file_cache={cached}"))?;
        file.expect(Activity {
            expect_overlap: true,
            ..Activity::default()
        });
        sum(&mut connection, &file)?;
        let mut activity = file.taken();
        assert!(activity.peak >= 2, "{:?}", activity.reads);
        activity.reads.sort_unstable();
        assert_eq!(activity.reads, blocks(file.bytes.len()));

        sum(&mut connection, &file)?;
        let again = file.taken().reads.len();
        assert_eq!(again, if cached { 0 } else { activity.reads.len() });
    }
    assert_eq!(HELPER_THREADS.used(), helpers);
    Ok(())
}

#[test]
fn without_async_threads_blocks_are_fetched_in_order() -> Result<()> {
    let _helpers = HELPERS.read().unwrap_or_else(PoisonError::into_inner);
    let mut connection = connect()?;
    connection.query("SET async_threads=0")?;
    let file = Fixture::register(&connection, "plain.csv", csv())?;
    sum(&mut connection, &file)?;
    let activity = file.taken();
    assert_eq!(activity.peak, 1);
    assert_eq!(activity.reads, blocks(file.bytes.len()));
    Ok(())
}

#[test]
fn a_failed_read_fails_the_query_and_leaves_nothing_behind() -> Result<()> {
    let _helpers = HELPERS.write().unwrap_or_else(PoisonError::into_inner);
    let mut connection = connect()?;
    let file = Fixture::register(&connection, "plain.csv", csv())?;
    let helpers = HELPER_THREADS.used();
    file.expect(Activity {
        fail: true,
        ..Activity::default()
    });
    let error = sum(&mut connection, &file).unwrap_err();
    assert!(error.to_string().contains("injected read failure"), "{error}");
    assert_eq!(HELPER_THREADS.used(), helpers);
    assert_eq!(file.taken().current, 0);
    sum(&mut connection, &file)
}

#[test]
fn a_compressed_file_is_read_in_growing_windows() -> Result<()> {
    let _helpers = HELPERS.read().unwrap_or_else(PoisonError::into_inner);
    let mut connection = connect()?;
    // Stored without compression, so that the file has several blocks.
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::none());
    encoder.write_all(&csv()).unwrap();
    let file = Fixture::register(&connection, "compressed.csv.gz", encoder.finish().unwrap())?;
    sum(&mut connection, &file)?;
    let activity = file.taken();
    let mut reads = activity.reads.clone();
    reads.sort_unstable();
    assert_eq!(reads, blocks(file.bytes.len()));
    sum(&mut connection, &file)?;
    assert!(file.taken().reads.is_empty());
    Ok(())
}

/// The limit of data that turns stale in `seconds`.
fn seconds_from_now(seconds: i64) -> Option<Freshness> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros();
    Some(Freshness::Until(
        i64::try_from(now).unwrap() + seconds * 1_000_000,
    ))
}

/// Reads the file with a new query and tells whether all of it came from the cache.
fn is_cached(connection: &mut Connection, file: &Fixture) -> Result<bool> {
    sum(connection, file)?;
    let reads = file.taken().reads.len();
    assert!(
        reads == 0 || reads == blocks(file.bytes.len()).len(),
        "{reads} reads"
    );
    Ok(reads == 0)
}

#[test]
fn cached_data_lasts_as_long_as_the_server_allows() -> Result<()> {
    let _helpers = HELPERS.read().unwrap_or_else(PoisonError::into_inner);
    let fresh = seconds_from_now(3600);
    let stale = seconds_from_now(-1);
    let never = Some(Freshness::Never);
    // Long enough for the first queries of all cases.
    let turns_stale = seconds_from_now(5);
    let mut cases = Vec::new();
    for case in [
        // The tag tells whether the file changed, however old the data is.
        ("VALIDATE_ALL", ("a", None), ("a", None), true),
        ("VALIDATE_ALL", ("a", turns_stale), ("a", fresh), true),
        ("VALIDATE_ALL", ("a", fresh), ("b", fresh), false),
        // Without a tag only the promised time counts.
        ("VALIDATE_ALL", ("", None), ("", None), false),
        ("VALIDATE_ALL", ("", fresh), ("", fresh), true),
        ("VALIDATE_ALL", ("", turns_stale), ("", fresh), false),
        // Data that arrives stale, or that may not be stored, serves one query.
        ("VALIDATE_ALL", ("a", stale), ("a", stale), false),
        ("VALIDATE_ALL", ("a", never), ("a", never), false),
        ("NO_VALIDATION", ("a", never), ("a", never), false),
        // Without validation the file is asked for again only once its data is stale.
        ("NO_VALIDATION", ("a", None), ("b", None), true),
        ("NO_VALIDATION", ("a", fresh), ("b", fresh), true),
        ("NO_VALIDATION", ("a", turns_stale), ("a", fresh), false),
    ] {
        let (validation, (tag, freshness), ..) = case;
        let mut connection = connect()?;
        connection.query(format!("SET validate_external_file_cache='{validation}'"))?;
        let file = Fixture::register(&connection, "plain.csv", csv())?;
        file.serve(tag, freshness);
        assert!(!is_cached(&mut connection, &file)?);
        cases.push((case, connection, file));
    }
    while !turns_stale.unwrap().is_over() {
        std::thread::sleep(Duration::from_millis(50));
    }
    for (case, mut connection, file) in cases {
        let (_, _, (tag, freshness), reused) = case;
        file.serve(tag, freshness);
        assert_eq!(is_cached(&mut connection, &file)?, reused, "{case:?}");
    }
    Ok(())
}

/// The blocks of an attached remote database are read once, those with metadata too: they
/// stay in the buffer pool, while blocks of a local file are read again to save memory.
#[test]
fn the_blocks_of_a_remote_database_are_read_once() -> Result<()> {
    let path = std::env::temp_dir().join(format!("remote-database-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    Database::open(path.to_str().unwrap(), &Config::default())?
        .connect()?
        .query(
            "CREATE TABLE t AS SELECT i, hash(i) a, hash(i + 1) b, hash(i + 2) c FROM range(1_000_000) r(i)",
        )?;
    let bytes = std::fs::read(&path).unwrap();
    std::fs::remove_file(&path).unwrap();

    let mut connection = Database::open_in_memory()?.connect()?;
    let file = Fixture::register(&connection, "blocks.db", bytes)?;
    connection.query("SET threads = 4")?;
    connection.query(format!("ATTACH '{}' AS remote (READ_ONLY)", file.path))?;
    file.taken();
    let query = "SELECT count(*), sum(a % 7), sum(b % 7), sum(c % 7) FROM remote.t";
    let first = connection.query(query)?;
    assert_eq!(first.value(0, 0).as_i64(), Some(1_000_000));
    let mut reads = file.taken().reads;
    let total = reads.len();
    reads.sort_unstable();
    reads.dedup();
    assert!(total > 20, "{total} reads of a database of 24 MB");
    assert_eq!(reads.len(), total, "a block was read twice");

    let again = connection.query(query)?;
    assert_eq!(again.value(1, 0), first.value(1, 0));
    assert_eq!(file.taken().reads.len(), 0, "the blocks are in memory already");
    Ok(())
}
