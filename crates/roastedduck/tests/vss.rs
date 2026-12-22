//! The vss extension: which queries use an HNSW index, and what they give. The extension's own tests
//! are run by `tools/slt`, and `scripts/vss-compatibility.py` compares the two engines.
use roastedduck::{Connection, Database, ErrorKind, Result, Value};

/// A database with an indexed table of three vectors.
fn setup() -> Result<Connection> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query("LOAD vss")?;
    connection.query("CREATE TABLE vectors(id INTEGER, vec FLOAT[2], label VARCHAR)")?;
    connection.query("INSERT INTO vectors VALUES (1,[1,0],'one'), (2,[0,1],'two'), (3,[-1,0],'three')")?;
    connection.query("CREATE INDEX vectors_hnsw ON vectors USING HNSW(vec)")?;
    Ok(connection)
}

/// A hundred vectors on a line, `[id, 0]`, with three labels, and some queries.
fn line() -> Result<Connection> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query("LOAD vss")?;
    connection.query("CREATE TABLE points(id INTEGER, vec FLOAT[2], label INTEGER)")?;
    connection.query("INSERT INTO points SELECT i, [i, 0]::FLOAT[2], i % 3 FROM range(100) r(i)")?;
    connection.query("CREATE INDEX points_hnsw ON points USING HNSW(vec)")?;
    connection.query("CREATE TABLE queries(qid INTEGER, q FLOAT[2])")?;
    connection
        .query("INSERT INTO queries VALUES (1, [10.2, 0]), (2, NULL), (3, [98.9, 0]), (4, [10.2, 0])")?;
    Ok(connection)
}

/// The rows, with `|` between the columns.
fn rows(connection: &mut Connection, sql: &str) -> Result<Vec<String>> {
    let result = connection.query(sql)?;
    (0..result.row_count())
        .map(|row| {
            let columns: Result<Vec<String>> = (0..result.column_count())
                .map(|column| match result.value(column, row) {
                    value if value.is_null() => Ok("NULL".to_owned()),
                    value => value.to_varchar(),
                })
                .collect();
            Ok(columns?.join("|"))
        })
        .collect()
}

fn error(connection: &mut Connection, sql: &str) -> String {
    match connection.query(sql) {
        Ok(_) => "no error".to_owned(),
        Err(error) => error.to_string(),
    }
}

/// The text of `EXPLAIN` or, with the option, of `EXPLAIN ANALYZE`.
fn explain(connection: &mut Connection, options: &str, sql: &str) -> Result<String> {
    connection
        .query(format!("EXPLAIN {options} {sql}"))?
        .value(1, 0)
        .to_varchar()
}

const SCAN: &str = "Hnsw Index Scan";
const JOIN: &str = "Hnsw Index Join";

#[test]
fn graph_scan_returns_projected_rows_and_real_index_metadata() -> Result<()> {
    let mut connection = setup()?;
    let sql = "SELECT label,id FROM vectors ORDER BY array_distance(vec,[1,0]::FLOAT[2]) LIMIT 2";
    assert_eq!(rows(&mut connection, sql)?, ["one|1", "two|2"]);
    assert!(explain(&mut connection, "", sql)?.contains(SCAN));
    assert_eq!(
        rows(
            &mut connection,
            "SELECT index_name,metric,dimensions,count,capacity >= count,approx_memory_usage > 0 \
             FROM pragma_hnsw_index_info() WHERE index_name='vectors_hnsw'",
        )?,
        ["vectors_hnsw|l2sq|2|3|true|true"]
    );
    connection.query("PRAGMA hnsw_compact_index('vectors_hnsw')")?;
    assert_eq!(connection.query(sql)?.value(1, 0), Value::integer(1));
    Ok(())
}

#[test]
fn prepared_scan_sees_local_inserts_updates_and_rollback() -> Result<()> {
    let mut connection = setup()?;
    connection.query(
        "PREPARE nearest AS SELECT id FROM vectors ORDER BY array_distance(vec,[2,0]::FLOAT[2]) LIMIT 1",
    )?;
    assert_eq!(rows(&mut connection, "EXECUTE nearest")?, ["1"]);
    connection.query("BEGIN")?;
    connection.query("INSERT INTO vectors VALUES (4,[2,0],'local')")?;
    assert_eq!(rows(&mut connection, "EXECUTE nearest")?, ["4"]);
    connection.query("UPDATE vectors SET vec=[3,0] WHERE id=4")?;
    connection.query("DELETE FROM vectors WHERE id=1")?;
    assert_eq!(rows(&mut connection, "EXECUTE nearest")?, ["4"]);
    connection.query("ROLLBACK")?;
    assert_eq!(rows(&mut connection, "EXECUTE nearest")?, ["1"]);
    Ok(())
}

#[test]
fn min_by_uses_the_index_and_sees_local_rows() -> Result<()> {
    let mut connection = setup()?;
    let sql = "SELECT min_by(id,array_distance(vec,[2,0]::FLOAT[2]),2) FROM vectors";
    assert_eq!(rows(&mut connection, sql)?, ["[1, 2]"]);
    assert!(explain(&mut connection, "", sql)?.contains(SCAN));
    connection.query("BEGIN")?;
    connection.query("INSERT INTO vectors VALUES (4,[2,0],'local')")?;
    assert_eq!(rows(&mut connection, sql)?, ["[4, 1]"]);
    connection.query("ROLLBACK")?;
    // The extension ends this one with an internal error.
    assert_eq!(
        error(
            &mut connection,
            "SELECT min_by(id,array_distance(vec,[2,0]::FLOAT[2]),NULL) FROM vectors"
        ),
        "Invalid Input Error: Invalid input for arg_min/arg_max: n value cannot be NULL"
    );
    Ok(())
}

#[test]
fn indexed_offset_matches_the_pinned_extension_quirk() -> Result<()> {
    let mut connection = setup()?;
    let sql = "SELECT id FROM vectors ORDER BY array_distance(vec,[1,0]::FLOAT[2]) LIMIT 1 OFFSET 1";
    // The extension removes the TopN and passes only its limit to the index.
    assert_eq!(rows(&mut connection, sql)?, ["1"]);
    connection.query("SET disabled_optimizers='extension'")?;
    assert_eq!(rows(&mut connection, sql)?, ["2"]);
    Ok(())
}

#[test]
fn null_query_element_preserves_the_pinned_internal_error() -> Result<()> {
    let mut connection = setup()?;
    let result =
        connection.query("SELECT id FROM vectors ORDER BY array_distance(vec,[1,NULL]::FLOAT[2]) LIMIT 1");
    let Err(error) = result else {
        return Err(roastedduck::Error::internal(
            "NULL query element unexpectedly succeeded",
        ));
    };
    assert_eq!(error.kind(), ErrorKind::Internal);
    assert_eq!(
        error.raw_message(),
        "Calling GetValueInternal on a value that is NULL"
    );
    Ok(())
}

#[test]
fn fetched_null_element_still_evaluates_the_sql_distance() -> Result<()> {
    let mut connection = setup()?;
    connection.query("INSERT INTO vectors VALUES (4,[1,NULL],'null element')")?;
    assert_eq!(
        error(
            &mut connection,
            "SELECT id FROM vectors ORDER BY array_distance(vec,[1,0]::FLOAT[2]) LIMIT 4"
        ),
        "Invalid Input Error: array_distance: left argument can not contain NULL values"
    );
    Ok(())
}

#[test]
fn selective_predicates_expand_duplicate_candidates_without_underfilling() -> Result<()> {
    let mut connection = setup()?;
    connection.query("CREATE TABLE duplicates(id INTEGER, vec FLOAT[2])")?;
    connection.query("INSERT INTO duplicates SELECT i,[0,0]::FLOAT[2] FROM range(1,129) r(i)")?;
    connection.query("CREATE INDEX duplicates_hnsw ON duplicates USING HNSW(vec)")?;
    for threshold in [112, 126] {
        let sql = format!(
            "SELECT array_distance(vec,[0,0]::FLOAT[2]) AS distance,id>{threshold} AS eligible \
             FROM duplicates WHERE id>{threshold} ORDER BY distance LIMIT 5"
        );
        // All vectors tie, so which rows are returned is not determined.
        let expected = if threshold == 112 { 5 } else { 2 };
        let actual = rows(&mut connection, &sql)?;
        assert_eq!(actual, vec!["0.0|true"; expected]);
        connection.query("SET disabled_optimizers='extension'")?;
        assert_eq!(actual, rows(&mut connection, &sql)?);
        connection.query("SET disabled_optimizers=''")?;
        let profile = explain(&mut connection, "(ANALYZE, FORMAT JSON)", &sql)?;
        assert!(
            profile.contains("HNSW Index") && profile.contains("duplicates_hnsw"),
            "{profile}"
        );
        assert!(!profile.contains("Exact scan"));
    }
    Ok(())
}

#[test]
fn filters_choose_the_rows_that_a_search_may_return() -> Result<()> {
    let mut connection = line()?;
    let nearest = |filter: &str| {
        format!(
            "SELECT id FROM points WHERE {filter} ORDER BY array_distance(vec, [50, 0]::FLOAT[2]) LIMIT 3"
        )
    };
    for (filter, expected) in [
        ("label = 1", ["49", "52", "46"].as_slice()),
        ("label = 1 AND id > 60", &["61", "64", "67"]),
        (
            "id IN (3, 90, 5, 7, 9, 11, 13, 15, 17, 40, 100, 200)",
            &["40", "17", "15"],
        ),
        ("label = 1 AND id = 3", &[]),
    ] {
        let sql = nearest(filter);
        assert_eq!(rows(&mut connection, &sql)?, expected, "{filter}");
        assert!(explain(&mut connection, "", &sql)?.contains(SCAN), "{filter}");
    }
    connection.query("SET hnsw_prefilter = false")?;
    let sql = nearest("label = 1");
    // Now the search finds the three nearest rows, of which the filter leaves one.
    assert!(explain(&mut connection, "", &sql)?.contains(SCAN));
    assert_eq!(rows(&mut connection, &sql)?, ["49"]);
    Ok(())
}

#[test]
fn only_the_metric_of_the_index_uses_it() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query("LOAD vss")?;
    connection.query("CREATE TABLE t(id INTEGER, vec FLOAT[2])")?;
    connection.query("INSERT INTO t SELECT i, [i, 100 - i]::FLOAT[2] FROM range(100) r(i)")?;
    for (metric, function, nearest) in [
        ("l2sq", "array_distance(vec, [20, 80]::FLOAT[2])", "20"),
        ("cosine", "array_cosine_distance(vec, [2, 8]::FLOAT[2])", "20"),
        (
            "cosine",
            "1 - array_cosine_similarity(vec, [2, 8]::FLOAT[2])",
            "20",
        ),
        ("ip", "array_negative_inner_product(vec, [2, 1]::FLOAT[2])", "99"),
    ] {
        let sql = format!("SELECT id FROM t ORDER BY {function} LIMIT 1");
        for indexed in ["l2sq", "cosine", "ip"] {
            connection.query(format!(
                "CREATE INDEX i ON t USING HNSW(vec) WITH (metric = '{indexed}')"
            ))?;
            assert_eq!(rows(&mut connection, &sql)?, [nearest], "{function}");
            assert_eq!(
                explain(&mut connection, "", &sql)?.contains(SCAN),
                indexed == metric,
                "{function} with {indexed}"
            );
            connection.query("DROP INDEX i")?;
        }
    }
    Ok(())
}

#[test]
fn lateral_join_uses_the_index_and_reports_local_rows() -> Result<()> {
    let mut connection = setup()?;
    connection.query("INSERT INTO vectors SELECT i,[i+10,20]::FLOAT[2],'extra' FROM range(4,33)r(i)")?;
    connection.query(
        "CREATE TABLE queries(qid INTEGER, q FLOAT[2]); INSERT INTO queries VALUES (10,[1,0]),(20,[0,1])",
    )?;
    let sql = "SELECT q.qid, v.id FROM queries q, LATERAL (SELECT id FROM vectors v ORDER BY array_distance(v.vec,q.q) LIMIT 1) v ORDER BY q.qid";
    // The join rule knows the plan with a delim join and the one with a materialized CTE.
    for delim_join_as_cte in [true, false] {
        connection.query(format!("SET delim_join_as_cte = {delim_join_as_cte}"))?;
        assert_eq!(rows(&mut connection, sql)?, ["10|1", "20|2"]);
        assert!(explain(&mut connection, "", sql)?.contains(JOIN));
        assert!(!explain(&mut connection, "ANALYZE", sql)?.contains("Exact scan"));
        connection.query("BEGIN")?;
        connection.query("DELETE FROM vectors WHERE id=1; INSERT INTO vectors VALUES (4,[1,0],'local')")?;
        assert_eq!(rows(&mut connection, sql)?, ["10|4", "20|2"]);
        assert!(explain(&mut connection, "ANALYZE", sql)?.contains("Exact scan"));
        connection.query("ROLLBACK")?;
        assert_eq!(rows(&mut connection, sql)?, ["10|1", "20|2"]);
    }
    Ok(())
}

/// Every shape of a lateral join gives the rows that it gives without the index.
#[test]
fn lateral_joins_give_the_exact_rows() -> Result<()> {
    let mut connection = line()?;
    let inner = "SELECT id FROM points p ORDER BY array_distance(p.vec, q.q), id LIMIT 2";
    let indexed = "SELECT id FROM points p ORDER BY array_distance(p.vec, q.q) LIMIT 2";
    for (outer, filter, uses_index) in [
        ("queries q, LATERAL (INNER) m", "", true),
        ("queries q LEFT JOIN LATERAL (INNER) m ON true", "", true),
        ("queries q, LATERAL (INNER) m", "WHERE label = 1", true),
        (
            "queries q LEFT JOIN LATERAL (INNER) m ON true",
            "WHERE label = 1 AND id = 2",
            true,
        ),
        ("queries q, LATERAL (INNER) m", "WHERE id > q.qid + 9", false),
    ] {
        let query = |inner: &str| {
            let inner = inner.replace("points p", &format!("points p {filter}"));
            format!(
                "SELECT qid, m.id FROM {} WHERE q IS NOT NULL ORDER BY ALL",
                outer.replace("INNER", &inner)
            )
        };
        let sql = query(indexed);
        assert_eq!(
            rows(&mut connection, &sql)?,
            rows(&mut connection, &query(inner))?,
            "{sql}"
        );
        assert_eq!(
            explain(&mut connection, "", &sql)?.contains(JOIN),
            uses_index,
            "{sql}"
        );
    }
    // An aggregate over the neighbors puts the distinct vectors into a CTE of their own.
    let sql = "SELECT qid, m.ids FROM queries q, LATERAL (SELECT list(id) AS ids FROM (
        SELECT id FROM points p ORDER BY array_distance(p.vec, q.q) LIMIT 2)) m WHERE q IS NOT NULL ORDER BY qid";
    assert_eq!(
        rows(&mut connection, sql)?,
        ["1|[10, 11]", "3|[99, 98]", "4|[10, 11]"]
    );
    assert!(explain(&mut connection, "", sql)?.contains(JOIN));
    // All distances to NULL are NULL, so the first rows are as good as others.
    let sql = format!("SELECT qid, m.id FROM queries q LEFT JOIN LATERAL ({indexed}) m ON true ORDER BY ALL");
    assert_eq!(
        rows(&mut connection, &sql)?,
        ["1|10", "1|11", "2|0", "2|1", "3|98", "3|99", "4|10", "4|11"]
    );
    Ok(())
}

/// A search finds the nearest rows of a vector, not those of another group.
#[test]
fn only_groups_of_a_vector_use_the_index() -> Result<()> {
    let mut connection = line()?;
    let pairs = "WITH d AS MATERIALIZED (SELECT q FROM queries WHERE q IS NOT NULL GROUP BY q),
        pairs AS (SELECT id, label, q, array_distance(q, vec) AS distance FROM d, points)";
    let window = |group: &str| {
        format!(
            "{pairs} SELECT id FROM (SELECT id, row_number() OVER (PARTITION BY {group} ORDER BY distance) AS n
             FROM pairs) WHERE n <= 1 ORDER BY id"
        )
    };
    let aggregate = |group: &str| {
        format!("{pairs} SELECT arg_min(id, distance) AS id FROM pairs GROUP BY {group} ORDER BY id")
    };
    for (sql, expected, uses_index) in [
        (window("q"), vec!["10", "99"], true),
        (aggregate("q"), vec!["10", "99"], true),
        (window("label"), vec!["10", "11", "99"], false),
        (aggregate("label"), vec!["10", "11", "99"], false),
        (window("q, label"), vec!["9", "10", "11", "97", "98", "99"], false),
        (window("1"), vec!["99"], false),
    ] {
        assert_eq!(rows(&mut connection, &sql)?, expected, "{sql}");
        assert_eq!(
            explain(&mut connection, "", &sql)?.contains(JOIN),
            uses_index,
            "{sql}"
        );
    }
    Ok(())
}

#[test]
fn the_macros_of_the_extension_join_two_tables() -> Result<()> {
    let mut connection = line()?;
    assert_eq!(
        rows(
            &mut connection,
            "SELECT left_tbl.qid, right_tbl.id FROM vss_join(queries, points, q, vec, 1)
             WHERE left_tbl.q IS NOT NULL ORDER BY ALL"
        )?,
        ["1|10", "3|99", "4|10"]
    );
    assert_eq!(
        rows(
            &mut connection,
            "SELECT qid, len(matches), matches[1].row.id FROM queries, vss_match(points, q, vec, 3)
             WHERE qid = 3"
        )?,
        ["3|3|99"]
    );
    Ok(())
}

#[test]
fn wrong_indexes_fail_with_the_messages_of_the_extension() -> Result<()> {
    let mut connection = setup()?;
    for (index, message) in [
        (
            "USING HNSW(vec) WITH (metric = 'l1')",
            "Binder Error: HNSW index 'metric' must be one of: 'ip', 'cosine', 'l2sq'",
        ),
        (
            "USING HNSW(vec) WITH (M = 1)",
            "Binder Error: HNSW index 'M' must be at least 2",
        ),
        (
            "USING HNSW(vec) WITH (ef_search = 0)",
            "Binder Error: HNSW index 'ef_search' must be at least 1",
        ),
        (
            "USING HNSW(vec) WITH (unknown = 0)",
            "Binder Error: Unknown option for HNSW index: 'unknown'",
        ),
        (
            "USING HNSW(id)",
            "Binder Error: HNSW index keys must be of type FLOAT[N]",
        ),
        (
            "USING HNSW(vec, vec)",
            "Binder Error: HNSW indexes can only be created over a single column of keys.",
        ),
    ] {
        for explain in ["", "EXPLAIN "] {
            assert_eq!(
                error(
                    &mut connection,
                    &format!("{explain}CREATE INDEX wrong ON vectors {index}")
                ),
                message,
                "{explain}{index}"
            );
        }
    }
    assert_eq!(
        error(
            &mut connection,
            "CREATE UNIQUE INDEX wrong ON vectors USING HNSW(vec)"
        ),
        "Not implemented Error: HNSW indexes do not support unique or primary key constraints"
    );
    assert_eq!(
        error(&mut connection, "PRAGMA hnsw_compact_index('wrong')"),
        "Catalog Error: Index with name wrong does not exist!\nDid you mean \"vectors_hnsw\"?"
    );
    Ok(())
}
