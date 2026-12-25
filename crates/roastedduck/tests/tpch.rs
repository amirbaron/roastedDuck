//! The TPC-H extension: `dbgen` generates DuckDB's data, row for row.
//!
//! The fingerprints are DuckDB 2.0.1's `bit_xor(hash(rowid, *COLUMNS(*)))` of each table,
//! which covers every value and its row position.
#![allow(clippy::unwrap_used)]

use roastedduck::{Connection, Database};

fn connect() -> Connection {
    let database = Database::open_in_memory().unwrap();
    database.load_extension("tpch").unwrap();
    database.connect().unwrap()
}

/// `(row count, fingerprint)` of table `name`.
fn fingerprint(connection: &mut Connection, name: &str) -> (String, String) {
    let result = connection
        .query(format!(
            "SELECT count(*), bit_xor(hash(rowid, *COLUMNS(*))) FROM {name}"
        ))
        .unwrap();
    (
        result.value(0, 0).to_varchar().unwrap(),
        result.value(1, 0).to_varchar().unwrap(),
    )
}

fn assert_fingerprints(connection: &mut Connection, suffix: &str, expected: &[(&str, &str, &str)]) {
    for &(table, count, hash) in expected {
        let name = format!("{table}{suffix}");
        assert_eq!(
            fingerprint(connection, &name),
            (count.to_owned(), hash.to_owned()),
            "{name}"
        );
    }
}

#[test]
fn dbgen_matches_duckdb() {
    let mut con = connect();
    con.query("CALL dbgen(sf=0.01)").unwrap();
    assert_fingerprints(
        &mut con,
        "",
        &[
            ("region", "5", "6839646406680276875"),
            ("nation", "25", "2695432270873647441"),
            ("supplier", "100", "55646365525742615"),
            ("customer", "1500", "11145079190855480461"),
            ("part", "2000", "2777162678021800452"),
            ("partsupp", "8000", "5401792040738438722"),
            ("orders", "15000", "8072540900608871615"),
            ("lineitem", "60175", "16206556262012141977"),
        ],
    );
}

#[test]
fn dbgen_generates_one_part_of_the_tables() {
    let mut con = connect();
    con.query("CALL dbgen(sf=1, children=100, step=7, suffix='_part')")
        .unwrap();
    assert_fingerprints(
        &mut con,
        "_part",
        &[
            ("supplier", "100", "12960955480521245293"),
            ("customer", "1500", "3006640059148349169"),
            ("part", "2000", "9535452729868231496"),
            ("partsupp", "8000", "7608765814521868643"),
            ("orders", "15000", "16602433838661056114"),
            ("lineitem", "60401", "11978258456326640024"),
        ],
    );
}

#[test]
fn queries_answers_and_pragma() {
    let mut con = connect();
    let queries = con.query("SELECT count(*) FROM tpch_queries()").unwrap();
    assert_eq!(queries.value(0, 0).to_varchar().unwrap(), "22");
    let answers = con
        .query("SELECT count(*), count(DISTINCT scale_factor) FROM tpch_answers()")
        .unwrap();
    assert_eq!(answers.value(0, 0).to_varchar().unwrap(), "66");
    assert_eq!(answers.value(1, 0).to_varchar().unwrap(), "3");
    con.query("CALL dbgen(sf=0.01)").unwrap();
    assert_eq!(con.query("PRAGMA tpch(1)").unwrap().row_count(), 4);
    assert_eq!(con.query("PRAGMA tpch((2 + 3) % 22 + 1)").unwrap().row_count(), 1);
    let error = con.query("PRAGMA tpch(23)").unwrap_err().to_string();
    assert!(error.contains("Out of range TPC-H query number 23"), "{error}");
}

#[test]
fn dbgen_validates_its_parameters() {
    let mut con = connect();
    let error = con
        .query("CALL dbgen(sf=0.01, children=2)")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("Step must be defined when children are defined"),
        "{error}"
    );
    let error = con.query("CALL dbgen(sf=NULL)").unwrap_err().to_string();
    assert!(error.contains("Cannot use NULL as function argument"), "{error}");
    let error = con
        .query("CALL dbgen(sf=0, catalog='nope')")
        .unwrap_err()
        .to_string();
    assert!(error.contains("Catalog \"nope\" does not exist!"), "{error}");
}
