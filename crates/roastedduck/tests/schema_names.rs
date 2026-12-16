//! Schema names are names, whatever bytes they hold (M3 part 1 review, backlog 2). A schema is
//! named by its path (`SchemaKey`); a NUL in a string or an identifier is part of one name and
//! never separates schemas, so no string can reach a nested schema it does not spell out. The
//! expected texts are DuckDB 2.0.1's (its official Python client, which passes NUL through),
//! without their location context.
use roastedduck::{Config, Connection, Database, Error, Result};

fn connection() -> Result<Connection> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query(
        "CREATE SCHEMA a; CREATE SCHEMA a.b; CREATE TABLE a.b.t(i INTEGER); INSERT INTO a.b.t VALUES (42);
         CREATE SEQUENCE a.b.s; CREATE TABLE plain(i INTEGER)",
    )?;
    Ok(connection)
}

type Answer = std::result::Result<Vec<Vec<String>>, String>;

/// The rows of `sql`, each value as text (NULL as `NULL`), or its error message without the
/// location context.
fn answer(connection: &mut Connection, sql: &str) -> Answer {
    match connection.query(sql) {
        Ok(result) => Ok((0..result.row_count())
            .map(|row| {
                (0..result.column_count())
                    .map(|column| {
                        let value = result.value(column, row);
                        if value.is_null() {
                            "NULL".to_owned()
                        } else {
                            value.to_varchar().unwrap_or_default()
                        }
                    })
                    .collect()
            })
            .collect()),
        Err(error) => {
            let message = error.to_string();
            Err(message.split("\n\nLINE ").next().unwrap_or_default().to_owned())
        }
    }
}

#[allow(
    clippy::unnecessary_wraps,
    reason = "the expected answer of a query that succeeds"
)]
fn rows(rows: &[&[&str]]) -> Answer {
    Ok(rows
        .iter()
        .map(|row| row.iter().map(|value| (*value).to_owned()).collect())
        .collect())
}

fn error(message: &str) -> Answer {
    Err(message.to_owned())
}

const NO_SCHEMA_A_NUL_B: &str =
    "Catalog Error: Table with name \"a\\0b.t\" does not exist because schema \"a\\0b\" does not exist.";

#[test]
fn identifiers_holding_nul_name_one_schema() -> Result<()> {
    let mut connection = connection()?;
    for (sql, expected) in [
        ("CREATE SCHEMA \"p\0q\"", rows(&[])),
        (
            "SELECT schema_name, length(schema_name) FROM duckdb_schemas() WHERE schema_name LIKE 'p%' ORDER BY ALL",
            rows(&[&["p\0q", "3"], &["pg_catalog", "10"]]),
        ),
        ("CREATE TABLE \"p\0q\".r(k INTEGER)", rows(&[])),
        ("SELECT * FROM \"p\0q\".r", rows(&[])),
        ("SELECT * FROM \"a\0b\".t", error(NO_SCHEMA_A_NUL_B)),
        ("SELECT * FROM memory.\"a\0b\".t", error(NO_SCHEMA_A_NUL_B)),
        (
            "CREATE TABLE \"a\0b\".t9(i INTEGER)",
            error("Catalog Error: Schema with name a\\0b does not exist!"),
        ),
        ("CREATE SCHEMA a.\"b\0c\"", rows(&[])),
        ("SELECT 1 AS \"x\0y\"", rows(&[&["1"]])),
        ("CREATE TABLE \"t\0u\"(i INTEGER)", rows(&[])),
        (
            "SELECT table_name, length(table_name) FROM duckdb_tables() WHERE table_name LIKE 't%' ORDER BY ALL",
            rows(&[&["t", "1"], &["t\0u", "3"]]),
        ),
        ("DESCRIBE \"a\0b\".t", error(NO_SCHEMA_A_NUL_B)),
        (
            "USE \"a\0b\"",
            error("Catalog Error: SET schema: No catalog + schema named \"a\\0b\" found."),
        ),
        (
            "DROP SCHEMA \"a\0b\"",
            error("Catalog Error: Schema with name a\\0b does not exist!"),
        ),
        ("DROP TABLE \"a\0b\".t", error(NO_SCHEMA_A_NUL_B)),
        ("ALTER TABLE \"a\0b\".t RENAME TO t2", error(NO_SCHEMA_A_NUL_B)),
        ("COMMENT ON TABLE \"a\0b\".t IS 'x'", error(NO_SCHEMA_A_NUL_B)),
        (
            "SHOW TABLES FROM \"a\0b\"",
            error("Catalog Error: SHOW TABLES FROM: No catalog + schema named \"memory.\"a\\0b\"\" found."),
        ),
    ] {
        assert_eq!(answer(&mut connection, sql), expected, "{sql:?}");
    }
    Ok(())
}

#[test]
fn strings_holding_nul_name_one_schema() -> Result<()> {
    let mut connection = connection()?;
    for (sql, expected) in [
        (
            "SET search_path = 'a' || chr(0) || 'b'",
            error("Catalog Error: SET search_path: No catalog + schema named \"a\\0b\" found."),
        ),
        (
            "SET search_path = 'a.b' || chr(0) || 'main'",
            error("Catalog Error: SET search_path: No catalog + schema named \"a.b\\0main\" found."),
        ),
        ("SELECT current_setting('search_path')", rows(&[&[""]])),
        (
            "SET schema = 'a' || chr(0) || 'b'",
            error("Catalog Error: SET schema: No catalog + schema named \"a\\0b\" found."),
        ),
        ("SELECT current_schema()", rows(&[&["main"]])),
        ("SELECT * FROM pragma_table_info('a' || chr(0) || 'b.t')", error(NO_SCHEMA_A_NUL_B)),
        (
            "SELECT * FROM pragma_table_info('a.b' || chr(0) || 't')",
            error("Catalog Error: Table with name b\\0t does not exist!\nDid you mean \"main.duckdb_types\"?"),
        ),
        (
            "SELECT * FROM pragma_table_info('plain' || chr(0))",
            error("Catalog Error: Table with name plain\\0 does not exist!\nDid you mean \"plain\"?"),
        ),
        ("PRAGMA table_info('a' || chr(0) || 'b.t')", error(NO_SCHEMA_A_NUL_B)),
        (
            "SELECT * FROM query_table('a' || chr(0) || 'b')",
            error("Catalog Error: Table with name a\\0b does not exist!\nDid you mean \"pg_tablespace\"?"),
        ),
        (
            "SELECT * FROM query_table(['a' || chr(0) || 'b', 't'])",
            error("Catalog Error: Table with name a\\0b does not exist!\nDid you mean \"pg_tablespace\"?"),
        ),
        (
            "SELECT nextval('a' || chr(0) || 'b.s')",
            error("Catalog Error: Sequence with name s does not exist!\nDid you mean \"memory.a.b.s\"?"),
        ),
        (
            "SELECT currval('a' || chr(0) || 'b.s')",
            error("Catalog Error: Sequence with name s does not exist!\nDid you mean \"memory.a.b.s\"?"),
        ),
        ("SELECT * FROM duckdb_table_sample('a' || chr(0) || 'b.t')", error(NO_SCHEMA_A_NUL_B)),
        ("SELECT * FROM pragma_storage_info('a' || chr(0) || 'b.t')", error(NO_SCHEMA_A_NUL_B)),
        ("SELECT * FROM pragma_show('a' || chr(0) || 'b.t')", error(NO_SCHEMA_A_NUL_B)),
        // A JSON string ends at its first NUL (`JsonDeserializer::ReadString`): "a\u0000b"
        // reads as "a".
        (
            "SELECT * FROM json_execute_serialized_sql(replace(json_serialize_sql('SELECT * FROM a.b.t'), \
             '\"a\"', '\"a\\u0000b\"'))",
            rows(&[&["42"]]),
        ),
    ] {
        assert_eq!(answer(&mut connection, sql), expected, "{sql:?}");
    }
    Ok(())
}

/// A top-level schema whose name holds NUL or the bytes the schema key escapes with is not the
/// nested schema the name would spell if those bytes separated schemas.
#[test]
fn names_never_collide_with_paths() -> Result<()> {
    let mut connection = connection()?;
    let names = ["a\0b", "a\u{1}b", "a\u{1}\u{2}b", "a\u{1}\u{1}b", "a\0", "\0b", "\0"];
    for (index, name) in names.iter().enumerate() {
        connection.query(format!(
            "CREATE SCHEMA \"{name}\"; CREATE TABLE \"{name}\".t AS SELECT {index} AS i"
        ))?;
    }
    for (index, name) in names.iter().enumerate() {
        assert_eq!(
            answer(&mut connection, &format!("SELECT i FROM \"{name}\".t")),
            rows(&[&[&index.to_string()]]),
            "{name:?}"
        );
        assert_eq!(
            answer(
                &mut connection,
                &format!("SELECT parent_schema FROM duckdb_schemas() WHERE schema_name = '{name}'")
            ),
            rows(&[&["NULL"]]),
            "{name:?}"
        );
    }
    assert_eq!(answer(&mut connection, "SELECT i FROM a.b.t"), rows(&[&["42"]]));
    // Dropping one leaves the others and the nested schema.
    connection.query("DROP SCHEMA \"a\0b\" CASCADE")?;
    assert_eq!(answer(&mut connection, "SELECT i FROM \"a\0b\".t"), error(NO_SCHEMA_A_NUL_B));
    assert_eq!(answer(&mut connection, "SELECT i FROM \"a\u{1}\u{2}b\".t"), rows(&[&["2"]]));
    assert_eq!(answer(&mut connection, "SELECT i FROM a.b.t"), rows(&[&["42"]]));
    Ok(())
}

/// A suggested entry of a nested schema is named by its whole path, each part written as an SQL
/// identifier (`QualifiedName::ToString`).
#[test]
fn suggestions_write_nested_paths_as_identifiers() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query(
        "CREATE SCHEMA a; CREATE SCHEMA a.b; CREATE SCHEMA a.\"b\0c\"; CREATE TABLE a.\"b\0c\".u(j INTEGER);
         CREATE SCHEMA a.\"B c\"; CREATE TABLE a.\"B c\".v(j INTEGER); CREATE SCHEMA a.\"select\";
         CREATE TABLE a.\"select\".\"W\"(j INTEGER)",
    )?;
    for (sql, expected) in [
        (
            "SELECT * FROM a.b.u",
            "Catalog Error: Table with name u does not exist!\nDid you mean \"memory.a.\"b\\0c\".u\"?",
        ),
        (
            "SELECT * FROM a.b.v",
            "Catalog Error: Table with name v does not exist!\nDid you mean \"memory.a.\"B c\".v\"?",
        ),
        (
            "SELECT * FROM a.b.\"W\"",
            "Catalog Error: Table with name W does not exist!\nDid you mean \"memory.a.\"select\".W\"?",
        ),
    ] {
        assert_eq!(answer(&mut connection, sql), error(expected), "{sql:?}");
    }
    Ok(())
}

/// The names are stored as they are, through the WAL and through a checkpoint.
#[test]
fn names_holding_nul_are_stored() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("roastedduck-schema-names-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|error| Error::internal(error.to_string()))?;
    for checkpoint in [false, true] {
        let path = dir.join(format!("names-{checkpoint}.db"));
        let path = path.to_string_lossy().into_owned();
        {
            let database = Database::open(&path, &Config::default())?;
            let mut connection = database.connect()?;
            connection.query("PRAGMA disable_checkpoint_on_shutdown")?;
            connection.query(
                "CREATE SCHEMA \"p\0q\"; CREATE TABLE \"p\0q\".\"r\0s\"(k INTEGER); \
                 INSERT INTO \"p\0q\".\"r\0s\" VALUES (1), (2); CREATE SCHEMA a; CREATE SCHEMA a.\"b\0c\"; \
                 CREATE TABLE a.\"b\0c\".u AS SELECT 7 AS j",
            )?;
            if checkpoint {
                connection.query("CHECKPOINT")?;
            }
        }
        let database = Database::open(&path, &Config::default())?;
        let mut connection = database.connect()?;
        for (sql, expected) in [
            ("SELECT sum(k)::INTEGER FROM \"p\0q\".\"r\0s\"", rows(&[&["3"]])),
            (
                "SELECT schema_name, parent_schema FROM duckdb_schemas() WHERE contains(schema_name, chr(0)) \
                 ORDER BY ALL",
                rows(&[&["b\0c", "a"], &["p\0q", "NULL"]]),
            ),
            ("SELECT j FROM a.\"b\0c\".u", rows(&[&["7"]])),
            (
                "SELECT * FROM a.b.u",
                error(
                    "Catalog Error: Table with name \"a.b.u\" does not exist because schema \"a.b\" does not exist.",
                ),
            ),
        ] {
            assert_eq!(answer(&mut connection, sql), expected, "{sql:?}, checkpoint: {checkpoint}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
