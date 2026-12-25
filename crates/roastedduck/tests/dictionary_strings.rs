//! Strings stored as a dictionary (`DICT_FSST`) are scanned as dictionary vectors, filtered
//! and computed on once per entry. The results are those of the same strings stored one by
//! one.

use roastedduck::{Connection, Database, Result, Value};

/// The columns of both tables: how each is computed from the row number `i`.
const COLUMNS: [(&str, &str); 6] = [
    ("few", "CASE WHEN i % 11 = 0 THEN NULL ELSE 'g' || (i % 5) END"),
    (
        "long",
        "CASE WHEN i % 101 = 3 THEN NULL ELSE 'a longer string value ' || (i % 300) END",
    ),
    ("filled", "'mode' || (i % 7)"),
    // More entries than a vector has rows.
    (
        "many",
        "CASE WHEN i % 50 = 1 THEN NULL ELSE 'entry ' || (i * 7919 % 6000) END",
    ),
    // Every string once: stored without a dictionary (`FSST_ONLY`).
    ("single", "'unique value ' || i"),
    ("late", "CASE WHEN i < 5000 THEN NULL ELSE '' || (i % 3) END"),
];

fn rows(connection: &mut Connection, query: &str) -> Result<Vec<Vec<Value>>> {
    let result = connection.query(query)?;
    let row = |row| {
        (0..result.column_count())
            .map(|column| result.value(column, row))
            .collect()
    };
    Ok((0..result.row_count()).map(row).collect())
}

fn assert_same(connection: &mut Connection, query: &str) -> Result<()> {
    let dictionary = rows(connection, &query.replace("{t}", "compressed"))?;
    let plain = rows(connection, &query.replace("{t}", "plain"))?;
    assert_eq!(dictionary, plain, "{query}");
    Ok(())
}

fn check(connection: &mut Connection) -> Result<()> {
    for (column, _) in COLUMNS {
        for predicate in [
            "IS NULL",
            "IS NOT NULL",
            "= 'g3'",
            "<> 'mode4'",
            "> 'g2'",
            "IN ('g1', 'entry 17', 'unique value 9000', '1', '')",
            "BETWEEN 'a' AND 'g3'",
            "LIKE '%1%'",
            "IS NOT DISTINCT FROM NULL",
        ] {
            for others in ["true", "i % 2 = 0", "i BETWEEN 3000 AND 3100", "filled = 'mode2'"] {
                assert_same(
                    connection,
                    &format!(
                        "SELECT count(*), sum(i), min({column}), max(upper({column})) FROM {{t}} \
                         WHERE {column} {predicate} AND {others}"
                    ),
                )?;
            }
        }
        for expression in [
            "length({c})",
            "{c} || '!'",
            "{c} = 'g3'",
            "{c} IS NOT DISTINCT FROM NULL",
            "coalesce({c}, 'none')",
            "{c}::BLOB",
            "[{c}]",
            "TRY_CAST({c} AS INTEGER)",
            "TRY(CAST({c} AS INTEGER))",
            "CASE WHEN {c} > 'g2' THEN lower({c}) ELSE few END",
        ] {
            let expression = expression.replace("{c}", column);
            assert_same(
                connection,
                &format!(
                    "SELECT {expression} AS x, few, count(*), sum(i) FROM {{t}} GROUP BY ALL ORDER BY ALL"
                ),
            )?;
            assert_same(
                connection,
                &format!("SELECT i, {expression}, {column} FROM {{t}} WHERE i % 97 = 0 ORDER BY i"),
            )?;
        }
    }
    Ok(())
}

fn compare(path: &std::path::Path) -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    let columns = COLUMNS
        .map(|(name, value)| format!("{value} AS \"{name}\""))
        .join(", ");
    for statement in [
        format!("ATTACH '{}' AS stored (STORAGE_VERSION 'v1.5.0')", path.display()),
        "USE stored".to_owned(),
        format!("CREATE TABLE compressed AS SELECT i, {columns} FROM range(12345) t(i)"),
        "CHECKPOINT".to_owned(),
        "SET force_compression = 'uncompressed'".to_owned(),
        "CREATE TABLE plain AS FROM compressed".to_owned(),
        "CHECKPOINT".to_owned(),
        "RESET force_compression".to_owned(),
    ] {
        connection.query(&statement)?;
    }
    let stored = |connection: &mut Connection, table: &str| {
        rows(
            connection,
            &format!(
                "SELECT DISTINCT compression FROM pragma_storage_info('{table}') \
                 WHERE segment_type = 'VARCHAR' ORDER BY ALL"
            ),
        )
    };
    assert_eq!(
        stored(&mut connection, "compressed")?,
        [[Value::varchar("DICT_FSST")]]
    );
    assert_eq!(
        stored(&mut connection, "plain")?,
        [[Value::varchar("Uncompressed")]]
    );
    check(&mut connection)?;
    // Updated vectors no longer come from the dictionary alone.
    for table in ["compressed", "plain"] {
        connection.query(&format!(
            "UPDATE {table} SET few = 'updated', many = NULL WHERE i % 777 = 5"
        ))?;
        connection.query(&format!("DELETE FROM {table} WHERE i % 13 = 2"))?;
    }
    check(&mut connection)
}

#[test]
fn dictionary_strings_give_the_results_of_plain_ones() -> Result<()> {
    let directory =
        std::env::temp_dir().join(format!("roastedduck-dictionary-strings-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("a directory for the database");
    let compared = compare(&directory.join("strings.duckdb"));
    let _ = std::fs::remove_dir_all(&directory);
    compared
}
