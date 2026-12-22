//! Avro files: the round trip with every codec, the order of rows, types DuckDB cannot write,
//! COPY options and damaged files. DuckDB's own tests are run by `tools/slt`.

use std::path::PathBuf;

use roastedduck::{Connection, Database};

const CODECS: [&str; 6] = ["null", "deflate", "snappy", "bzip2", "lzma", "zstandard"];

/// A new directory below the temporary directory, removed when dropped, and a connection with
/// the extension loaded.
struct Fixture {
    directory: PathBuf,
    connection: Connection,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let directory = std::env::temp_dir().join(format!("avro-{name}-{}", std::process::id()));
        std::fs::create_dir(&directory).expect("the test directory is new");
        let database = Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        connection.query("LOAD avro").unwrap();
        connection.query("SET threads = 4").unwrap();
        Self {
            directory,
            connection,
        }
    }

    /// The first column of the first row, or the error. `@` stands for the directory.
    fn value(&mut self, sql: &str) -> Result<String, String> {
        let sql = sql.replace('@', self.directory.to_str().expect("a UTF-8 path"));
        let result = self.connection.query(&sql).map_err(|error| error.to_string())?;
        if result.row_count() == 0 {
            return Ok(String::new());
        }
        Ok(result
            .value(0, 0)
            .to_varchar()
            .unwrap_or_else(|_| "NULL".to_owned()))
    }

    fn run(&mut self, sql: &str) {
        self.value(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

#[test]
fn every_codec_restores_the_rows() {
    let mut test = Fixture::new("codecs");
    test.run(
        "CREATE TABLE t AS SELECT i, i % 3 = 0 AS b, i / 7 AS d, (i / 7)::FLOAT AS f, 'text ' || i AS s, \
         ('bytes ' || i)::BLOB AS y, DATE '1969-12-01' + i::INTEGER AS day, \
         TIMESTAMP '1969-12-31 23:00:00' + INTERVAL (i) SECOND AS ts, (i / 8)::DECIMAL(20, 3) AS n, \
         CASE WHEN i % 5 > 0 THEN {'a': i, 'l': [i, NULL]} END AS r, MAP {'k' || i: i} AS m, \
         CASE WHEN i % 2 = 0 THEN range(i % 4) END AS l FROM range(5000) x(i)",
    );
    for codec in CODECS {
        test.run(&format!(
            "COPY t TO '@/{codec}.avro' (FORMAT avro, CODEC '{codec}')"
        ));
        for (left, right) in [("t", "f"), ("f", "t")] {
            let missing = test.value(&format!(
                "WITH f AS (FROM read_avro('@/{codec}.avro')) \
                 SELECT count(*) FROM (FROM {left} EXCEPT ALL FROM {right})"
            ));
            assert_eq!(
                missing.as_deref(),
                Ok("0"),
                "{codec}: rows of {left} missing in {right}"
            );
        }
    }
}

#[test]
fn parallel_scans_keep_the_order_of_rows() {
    let mut test = Fixture::new("order");
    test.run("COPY (SELECT i FROM range(300000) t(i)) TO '@/a.avro' (FORMAT avro)");
    test.run("COPY (SELECT i FROM range(300000, 300010) t(i)) TO '@/b.avro' (FORMAT avro)");
    test.run("CREATE TABLE t AS SELECT i FROM read_avro(['@/a.avro', '@/b.avro'])");
    assert_eq!(
        test.value("SELECT count(*) FILTER (i <> rowid) || ' of ' || count(*) FROM t")
            .unwrap(),
        "0 of 300010"
    );
    assert_eq!(
        test.value("SELECT i FROM read_avro('@/*.avro') LIMIT 1 OFFSET 299999")
            .unwrap(),
        "299999"
    );
}

/// DuckDB rejects the small integers and `TIMESTAMP_S`, and writes `TIMESTAMP_MS` as the
/// microseconds the schema does not ask for.
#[test]
fn writes_types_duckdb_cannot() {
    let mut test = Fixture::new("types");
    test.run(
        "COPY (SELECT (-5)::TINYINT AS a, 300::SMALLINT AS b, 200::UTINYINT AS c, 60000::USMALLINT AS d, \
         4000000000::UINTEGER AS e, TIMESTAMP_S '2024-02-29 01:02:03' AS s, \
         TIMESTAMP_MS '2024-02-29 01:02:03.004' AS ms) TO '@/t.avro' (FORMAT avro)",
    );
    assert_eq!(
        test.value("SELECT [a, b, c, d, e]::VARCHAR || ' ' || s || ' ' || ms FROM read_avro('@/t.avro')")
            .unwrap(),
        "[-5, 300, 200, 60000, 4000000000] 2024-02-29 01:02:03 2024-02-29 01:02:03.004"
    );
}

#[test]
fn metadata_cannot_replace_the_schema() {
    let mut test = Fixture::new("metadata");
    for key in ["avro.schema", "avro.codec"] {
        let error = test
            .value(&format!(
                "COPY (SELECT 1 AS a) TO '@/t.avro' (FORMAT avro, METADATA {{'{key}': 'x'}})"
            ))
            .unwrap_err();
        assert!(error.contains("is reserved for the Avro format"), "{error}");
    }
    test.run("COPY (SELECT 1 AS a) TO '@/t.avro' (FORMAT avro, METADATA {'origin': 'here'})");
    assert_eq!(test.value("SELECT a FROM read_avro('@/t.avro')").unwrap(), "1");
}

/// A damaged file gives an error or other values, but it neither ends the process nor takes
/// memory for sizes the file only claims to have.
#[test]
fn survives_damaged_files() {
    let mut test = Fixture::new("damage");
    test.run("SET memory_limit = '500MB'");
    let rows = "SELECT i, 'text ' || i AS s, [i, NULL] AS l, {'a': i / 3} AS r, MAP {'k': i} AS m, \
                i::DECIMAL(20, 2) AS n FROM range(20) t(i)";
    let mut random = 88_172_645_463_325_252_u64;
    let mut next = move |limit: usize| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        usize::try_from(random % limit as u64).unwrap()
    };
    for codec in CODECS {
        test.run(&format!(
            "COPY ({rows}) TO '@/{codec}.avro' (FORMAT avro, CODEC '{codec}')"
        ));
        let file = std::fs::read(test.directory.join(format!("{codec}.avro"))).unwrap();
        for _ in 0..100 {
            let mut damaged = file.clone();
            for _ in 0..=next(3) {
                let at = next(damaged.len());
                damaged[at] = u8::try_from(next(256)).unwrap();
            }
            if next(4) == 0 {
                damaged.truncate(next(damaged.len()));
            }
            std::fs::write(test.directory.join("damaged.avro"), damaged).unwrap();
            for query in ["read_avro", "avro_metadata"] {
                if let Err(error) = test.value(&format!(
                    "SELECT count(COLUMNS(*)) FROM {query}('@/damaged.avro')"
                )) {
                    assert!(!error.contains("INTERNAL"), "{codec}: {error}");
                }
            }
        }
    }
}
