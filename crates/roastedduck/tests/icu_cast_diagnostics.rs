//! Exact DuckDB 2.0.1 cast diagnostics. Reported errors underline the entire cast.
//! Direct BIT parsing errors preserve the offending byte without adding query context.
#![allow(clippy::unwrap_used)]

use roastedduck::{Connection, Database};

fn connection() -> Connection {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection.query("LOAD icu; SET TimeZone='UTC'").unwrap();
    connection
}

/// A failing cast reports `message` with the query context; the same cast under `TRY_CAST` is NULL.
fn assert_reported_and_try_null(connection: &mut Connection, cast: &str, message: &str) {
    let sql = format!("SELECT hex(CAST(CAST({cast}) AS VARCHAR))");
    let error = connection.query(&sql).unwrap_err().to_string();
    assert!(error.starts_with(&format!("{message}\n\nLINE 1: SELECT hex(")), "{sql}: {error}");
    let sql = format!("SELECT hex(CAST(TRY_CAST({cast}) AS VARCHAR))");
    assert!(connection.query(&sql).unwrap().value(0, 0).is_null(), "{sql}");
}

/// TIMESTAMPTZ -> TIMESTAMP_NS out of range (2.0.1 `TryCastTimestampBase`). C++ 2.0.1 also casts
/// `'294247-01-10 04:00:54.775806'` to TIMESTAMPTZ, which roastedDuck's ICU calendar still refuses
/// (2.0.1's ICU extension has its own calendar: M8).
#[test]
fn timestamp_tz_to_ns_failures_are_reported_and_try_cast_null() {
    let mut connection = connection();
    for timestamp in [
        "0001-01-01 00:00:00",
        "290309-12-22 (BC) 00:00:00",
        "1677-09-21 00:12:43.145224",
        "2262-04-11 23:47:16.854776",
    ] {
        assert_reported_and_try_null(
            &mut connection,
            &format!("CAST('{timestamp}' AS TIMESTAMPTZ) AS TIMESTAMP_NS"),
            "Conversion Error: Could not convert Timestamp to higher precision.",
        );
    }
    let sql = "SELECT CAST(CAST('1677-09-21 00:12:43.145225' AS TIMESTAMPTZ) AS TIMESTAMP_NS)::VARCHAR";
    assert_eq!(
        connection.query(sql).unwrap().value(0, 0).to_varchar().unwrap(),
        "1677-09-21 00:12:43.145225"
    );
}

#[test]
fn icu_date_overflow_uses_physical_storage_type_names() {
    let mut connection = connection();
    for date in ["5877641-06-25 (BC)", "5877642-06-25 (BC)", "5881580-07-10"] {
        assert_reported_and_try_null(
            &mut connection,
            &format!("CAST('{date}' AS DATE) AS TIMESTAMPTZ"),
            &format!("Conversion Error: Type INT32 with value {date} can't be cast to the destination type INT64"),
        );
    }
}

#[test]
fn reported_constant_cast_failure_retains_context_and_try_cast_null() {
    let mut connection = connection();
    assert_eq!(
        connection
            .query("SELECT CAST('not an integer' AS INTEGER)")
            .unwrap_err()
            .to_string(),
        "Conversion Error: Could not convert string 'not an integer' to INT32\n\n\
         LINE 1: SELECT CAST('not an integer' AS INTEGER)\n               ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^"
    );
    let result = connection
        .query("SELECT TRY_CAST('not an integer' AS INTEGER)")
        .unwrap();
    assert!(result.value(0, 0).is_null());
}

#[test]
fn reported_vector_cast_failure_retains_alias_and_context() {
    let mut connection = connection();
    assert_eq!(
        connection
            .query("SELECT CAST(i AS INTEGER) FROM (VALUES ('1'),('bad'))t(i)")
            .unwrap_err()
            .to_string(),
        "Conversion Error: Could not convert string 'bad' to INT32 when casting from source column i\n\n\
         LINE 1: SELECT CAST(i AS INTEGER) FROM (VALUES ('1'),('bad'))t(i)\n               ^^^^^^^^^^^^^^^^^^"
    );
    let result = connection
        .query("SELECT TRY_CAST(i AS INTEGER) FROM (VALUES ('1'),('bad'))t(i)")
        .unwrap();
    assert_eq!(result.value(0, 0).to_varchar().unwrap(), "1");
    assert!(result.value(0, 1).is_null());
}

#[test]
fn interval_reported_failures_retain_query_context() {
    let mut connection = connection();
    let cases: &[(&str, &[u8])] = &[
        ("SELECT hex(CAST(CAST(CAST('' AS VARCHAR) AS INTERVAL) AS VARCHAR))", b"Conversion Error: Could not convert string '' to INTERVAL\n\nLINE 1: SELECT hex(CAST(CAST(CAST('' AS VARCHAR) AS INTERVAL) AS VARCHAR))\n                        ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^"),
    ];
    for (sql, expected) in cases {
        assert_eq!(connection.query(sql).unwrap_err().to_bytes(), *expected, "{sql}");
    }
}

/// 2.0.1's BIT -> number casts report their failures through the cast (`TRY_CAST` gives NULL).
#[test]
fn bit_numeric_overflow_retains_context_and_try_cast_null() {
    let mut connection = connection();
    let sql = "SELECT hex(CAST(CAST(CAST('111111111' AS BIT) AS BOOLEAN) AS VARCHAR))";
    assert_eq!(
        connection.query(sql).unwrap_err().to_bytes(),
        b"Conversion Error: Bitstring doesn't fit inside of UINT8\n\nLINE 1: SELECT hex(CAST(CAST(CAST('111111111' AS BIT) AS BOOLEAN) AS VARCHAR))\n                        ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^"
    );
    let sql = "SELECT hex(CAST(TRY_CAST(CAST('111111111' AS BIT) AS BOOLEAN) AS VARCHAR))";
    assert!(connection.query(sql).unwrap().value(0, 0).is_null());
}

/// The empty string is the BIT `0` in 2.0.1 (its padding byte and one data byte); an invalid
/// character from an ENUM fails during execution, without query context.
#[test]
fn string_bit_failures_do_not_acquire_query_context() {
    let mut connection = connection();
    let sql = "SELECT hex(CAST(CAST(CAST('' AS VARCHAR) AS BIT) AS VARCHAR))";
    assert_eq!(connection.query(sql).unwrap().value(0, 0).to_varchar().unwrap(), "30");
    let sql = "SELECT hex(CAST(CAST(CAST('a' AS ENUM('a', 'b', 'c')) AS BIT) AS VARCHAR))";
    assert_eq!(
        connection.query(sql).unwrap_err().to_bytes(),
        b"Conversion Error: Invalid character encountered in string -> bit conversion: 'a'"
    );
}

#[test]
fn invalid_bit_vector_omits_alias_and_only_nulls_the_bad_row_on_try_cast() {
    let mut connection = connection();
    let sql = "SELECT CAST(i AS BIT) FROM (VALUES ('1'),('a'))t(i)";
    assert_eq!(
        connection.query(sql).unwrap_err().to_bytes(),
        b"Conversion Error: Invalid character encountered in string -> bit conversion: 'a'"
    );
    let sql = "SELECT TRY_CAST(i AS BIT)::VARCHAR FROM (VALUES ('1'),('a'))t(i)";
    let result = connection.query(sql).unwrap();
    assert_eq!(result.value(0, 0).to_varchar().unwrap(), "1");
    assert!(result.value(0, 1).is_null());
}

#[test]
fn blob_uuid_errors_preserve_non_utf8_bytes() {
    let mut connection = connection();
    let cases: &[(&str, &[u8])] = &[
        ("SELECT hex(CAST(CAST(CAST('\\xAA\\xBB' AS BLOB) AS UUID) AS VARCHAR))", b"Conversion Error: Could not convert string '\xaa\xbb' to INT128\n\nLINE 1: SELECT hex(CAST(CAST(CAST('\\xAA\\xBB' AS BLOB) AS UUID) AS VARCHAR))\n                        ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^"),
        ("SELECT hex(CAST(CAST(CAST('\\x00\\x01\\xFF' AS BLOB) AS UUID) AS VARCHAR))", b"Conversion Error: Could not convert string '\\0\x01\xff' to INT128\n\nLINE 1: SELECT hex(CAST(CAST(CAST('\\x00\\x01\\xFF' AS BLOB) AS UUID) AS VARCHAR))\n                        ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^"),
        ("SELECT hex(CAST(CAST(CAST('\\xaa' AS BLOB) AS UUID) AS VARCHAR))", b"Conversion Error: Could not convert string '\xaa' to INT128\n\nLINE 1: SELECT hex(CAST(CAST(CAST('\\xaa' AS BLOB) AS UUID) AS VARCHAR))\n                        ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^"),
    ];
    for (sql, expected) in cases {
        assert_eq!(connection.query(sql).unwrap_err().to_bytes(), *expected, "{sql}");
    }
}

#[test]
fn invalid_unicode_bit_diagnostics_preserve_first_source_byte() {
    let mut connection = connection();
    let cases: &[(&str, &[u8])] = &[
        (
            "SELECT hex(CAST(CAST(CAST('ü' AS VARCHAR) AS BIT) AS VARCHAR))",
            b"Conversion Error: Invalid character encountered in string -> bit conversion: '\xc3'",
        ),
        (
            "SELECT hex(CAST(CAST(CAST('😀' AS VARCHAR) AS BIT) AS VARCHAR))",
            b"Conversion Error: Invalid character encountered in string -> bit conversion: '\xf0'",
        ),
    ];
    for (sql, expected) in cases {
        assert_eq!(connection.query(sql).unwrap_err().to_bytes(), *expected, "{sql}");
    }
}
