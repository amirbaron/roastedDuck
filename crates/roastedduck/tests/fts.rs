//! The fts extension: autoload, options, incremental indexes, every kind of search, and errors.
//! The expected scores are those of DuckDB 2.0.1 with its official extension. The extension's own
//! tests are run by `tools/slt`, and `scripts/fts-compatibility.py` compares the two engines.
use roastedduck::{Config, Connection, Database, Result, Value};

const DOCUMENTS: &str = "CREATE TABLE docs(id INTEGER NOT NULL, title VARCHAR, body VARCHAR);
    INSERT INTO docs VALUES
        (1, 'Quick foxes', 'the quick brown fox jumps over a lazy dog'),
        (2, 'Slow dogs', 'a dog sleeps; the fox runs quickly'),
        (3, 'Birds', 'blue birds fly over the ocean'),
        (4, NULL, 'databases store connected documents')";

/// A database with [`DOCUMENTS`] and an index with the options.
fn indexed(options: &str) -> Result<Connection> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query("LOAD json")?;
    connection.query("LOAD fts")?;
    connection.query(DOCUMENTS)?;
    connection.query(format!(
        "PRAGMA create_fts_index('docs', 'id', 'title', 'body'{options})"
    ))?;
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

/// The documents `match_bm25` finds, with their scores.
fn matches(connection: &mut Connection, arguments: &str) -> Result<Vec<String>> {
    rows(
        connection,
        &format!(
            "SELECT id, printf('%.6f', score)
             FROM (SELECT id, fts_main_docs.match_bm25(id, {arguments}) AS score FROM docs)
             WHERE score IS NOT NULL ORDER BY id"
        ),
    )
}

/// The documents a layered search finds, with their scores.
fn layered(connection: &mut Connection, function: &str, arguments: &str) -> Result<Vec<String>> {
    rows(
        connection,
        &format!(
            "SELECT docname, printf('%.6f', score) FROM fts_main_docs.{function}({arguments}) ORDER BY docname"
        ),
    )
}

fn error(connection: &mut Connection, sql: &str) -> String {
    match connection.query(sql) {
        Ok(_) => "no error".to_owned(),
        Err(error) => error.to_string(),
    }
}

#[test]
fn fts_autoload_index_rank_rebuild_and_drop() -> Result<()> {
    let db = Database::open(
        "",
        &Config {
            load_extensions: false,
            options: vec![("autoload_known_extensions".into(), Value::boolean(true))],
            ..Config::default()
        },
    )?;
    let mut c = db.connect()?;
    assert_eq!(
        c.query("SELECT stem('connections', 'porter')")?.value(0, 0),
        Value::varchar("connect")
    );
    c.query("CREATE TABLE documents(id INTEGER, body VARCHAR); INSERT INTO documents VALUES (1, 'red fox running'), (2, 'blue bird'), (3, 'red fox fox')")?;
    c.query(
        "PRAGMA create_fts_index('documents', 'id', 'body', stemmer='none', stopwords='none', lower=false)",
    )?;
    assert_eq!(
        c.query("SELECT count(*) FROM fts_main_documents.dict WHERE term='running'")?
            .value(0, 0),
        Value::bigint(1)
    );
    assert_eq!(c.query("SELECT id FROM documents WHERE fts_main_documents.match_bm25(id, 'fox') IS NOT NULL ORDER BY fts_main_documents.match_bm25(id, 'fox') DESC")?.value(0, 0), Value::integer(3));
    assert!(
        c.query("PRAGMA create_fts_index('documents', 'id', 'body')")
            .is_err()
    );
    c.query("PRAGMA create_fts_index('documents', 'id', '*', overwrite=true)")?;
    assert_eq!(
        c.query("SELECT count(*) FROM fts_main_documents.dict WHERE term='run'")?
            .value(0, 0),
        Value::bigint(1)
    );
    c.query("PRAGMA drop_fts_index('documents')")?;
    assert!(c.query("PRAGMA drop_fts_index('documents')").is_err());
    Ok(())
}

#[test]
fn fts_pragma_autoload_and_named_parameter_validation() -> Result<()> {
    let db = Database::open(
        "",
        &Config {
            load_extensions: false,
            options: vec![("autoload_known_extensions".into(), Value::boolean(true))],
            ..Config::default()
        },
    )?;
    let mut c = db.connect()?;
    c.query("CREATE TABLE docs(id INT, text VARCHAR); INSERT INTO docs VALUES (1, 'Running')")?;
    c.query("PRAGMA create_fts_index('docs', 'id', 'text', stemmer='none', stopwords='none', lower=false)")?;
    assert_eq!(
        c.query("SELECT term FROM fts_main_docs.dict")?.value(0, 0),
        Value::varchar("Running")
    );
    assert!(
        c.query("PRAGMA create_fts_index('docs', 'id', 'text', unknown_option=true)")
            .is_err()
    );
    Ok(())
}

#[test]
fn an_index_of_another_catalog_is_found_and_survives_a_failed_rebuild() -> Result<()> {
    let mut c = Database::open_in_memory()?.connect()?;
    c.query("LOAD fts")?;
    c.query("ATTACH ':memory:' AS other; CREATE TABLE other.main.d(id INT, body VARCHAR); INSERT INTO other.main.d VALUES (1, 'original')")?;
    let create = "PRAGMA create_fts_index('other.main.d', 'id', 'body', stemmer='none', stopwords='none')";
    c.query(create)?;
    assert!(error(&mut c, create).contains("a FTS index already exists on table 'main.d'"));
    let stemmer =
        "PRAGMA create_fts_index('other.main.d', 'id', 'body', overwrite=true, stemmer='not_a_stemmer')";
    assert!(error(&mut c, stemmer).contains("Unrecognized stemmer 'not_a_stemmer'"));
    assert_eq!(
        rows(&mut c, "SELECT term FROM other.fts_main_d.dict")?,
        ["original"]
    );
    c.query("PRAGMA drop_fts_index('other.main.d')")?;
    assert!(
        error(&mut c, "PRAGMA drop_fts_index('other.main.d')")
            .contains("a FTS index does not exist on table 'main.d'")
    );
    Ok(())
}

#[test]
fn match_bm25_scores_by_field() -> Result<()> {
    let mut c = indexed("")?;
    assert_eq!(matches(&mut c, "'fox dog'")?, ["1|0.642379", "2|0.678267"]);
    assert_eq!(
        matches(&mut c, "'fox dog', fields := 'body', conjunctive := 1")?,
        ["1|0.543544", "2|0.589370"]
    );
    assert_eq!(matches(&mut c, "'unknown'")?, Vec::<String>::new());
    Ok(())
}

#[test]
fn layered_search_has_every_mode() -> Result<()> {
    let mut c = indexed(", layered_search=true")?;
    for (arguments, expected) in [
        ("'conected'", &["4|0.479130"][..]),
        ("'bir', query_mode := 'autocomplete'", &["3|0.643574"]),
        ("'brown fox', query_mode := 'phrase'", &["1|0.743831"]),
        ("'fox brown', query_mode := 'phrase'", &[]),
        ("'over a la', query_mode := 'phrase_prefix'", &["1|0.401250"]),
        (
            "'dog fox', query_mode := 'near', near_distance := 2",
            &["2|0.589370"],
        ),
        ("'*cean', query_mode := 'wildcard'", &["3|1.000000"]),
        (
            "'dog', field_weights := MAP {'title': 3.0}, scoring_model := 'best_fields', tie_breaker := 0.3",
            &["1|0.271772", "2|0.813514"],
        ),
    ] {
        assert_eq!(
            layered(&mut c, "search_layered_bm25", arguments)?,
            expected,
            "{arguments}"
        );
    }
    Ok(())
}

#[test]
fn boolean_queries_combine_searches() -> Result<()> {
    let mut c = indexed(", layered_search=true")?;
    for (query, expected) in [
        (
            r#"'{"must": [{"query": "fox"}], "must_not": [{"query": "lazy"}]}'"#,
            &["2|0.294685"][..],
        ),
        (
            r#"'{"should": [{"query": "ocean"}, {"query": "brown fox", "query_mode": "phrase", "boost": 2}],
                 "minimum_should_match": 1}'"#,
            &["1|1.487662", "3|0.558985"],
        ),
    ] {
        assert_eq!(
            layered(&mut c, "search_layered_bm25_query", query)?,
            expected,
            "{query}"
        );
    }
    Ok(())
}

#[test]
fn an_incremental_index_follows_its_table() -> Result<()> {
    for options in [
        ", incremental=true",
        ", incremental=true, cluster_terms=true",
        ", incremental=true, layered_search=true",
        ", incremental=true, layered_search=true, cluster_terms=true",
    ] {
        let mut c = indexed(options)?;
        c.query("INSERT INTO docs VALUES (5, 'Zebra', 'a zebra and a fox')")?;
        assert_eq!(
            matches(&mut c, "'zebra fox'")?,
            ["1|0.279421", "2|0.217162", "5|1.224092"],
            "{options}"
        );
        c.query("BEGIN")?;
        c.query("DELETE FROM docs WHERE id = 5")?;
        assert_eq!(
            rows(&mut c, "FROM fts_main_docs.dict WHERE term = 'zebra'")?,
            Vec::<String>::new()
        );
        c.query("ROLLBACK")?;
        c.query("DELETE FROM docs WHERE id IN (1, 5)")?;
        assert_eq!(matches(&mut c, "'zebra fox'")?, ["2|0.400747"], "{options}");
        // DuckDB maintains the index on INSERT and DELETE only: an UPDATE leaves it as it is.
        c.query("UPDATE docs SET body = 'a zebra' WHERE id = 2")?;
        assert_eq!(matches(&mut c, "'zebra fox'")?, ["2|0.400747"], "{options}");
        c.query("DELETE FROM docs WHERE id = 2")?;
        c.query("INSERT INTO docs VALUES (2, 'Zebra', 'blue zebra')")?;
        // The same index as one made from the changed table.
        let contents = "SELECT term, df FROM fts_main_docs.dict
                        UNION ALL SELECT 'total', total_len FROM fts_main_docs.stats
                        ORDER BY ALL";
        let followed = rows(&mut c, contents)?;
        c.query("PRAGMA create_fts_index('docs', 'id', 'title', 'body', overwrite=true)")?;
        assert_eq!(followed, rows(&mut c, contents)?, "{options}");
        assert!(rows(&mut c, "FROM duckdb_triggers()")?.is_empty(), "{options}");
    }
    Ok(())
}

#[test]
fn an_incremental_index_persists() -> Result<()> {
    let directory = std::env::temp_dir().join(format!("fts-persists-{}", std::process::id()));
    std::fs::create_dir(&directory).expect("the test directory is new");
    let path = directory.join("index.db");
    let path = path.to_str().expect("a UTF-8 path");
    let config = Config {
        options: vec![("storage_compatibility_version".into(), Value::varchar("latest"))],
        ..Config::default()
    };
    {
        let mut c = Database::open(path, &config)?.connect()?;
        c.query("LOAD fts")?;
        c.query(DOCUMENTS)?;
        c.query(
            "PRAGMA create_fts_index('docs', 'id', 'title', 'body', incremental=true, layered_search=true)",
        )?;
        c.query("CHECKPOINT")?;
        c.query("INSERT INTO docs VALUES (5, 'Zebra', 'a zebra and a fox')")?;
    }
    {
        let mut c = Database::open(path, &config)?.connect()?;
        c.query("LOAD fts")?;
        c.query("DELETE FROM docs WHERE id = 1")?;
        assert_eq!(layered(&mut c, "search_layered_bm25", "'zebra'")?.len(), 1);
        assert_eq!(rows(&mut c, "SELECT num_docs FROM fts_main_docs.stats")?, ["4"]);
    }
    std::fs::remove_dir_all(&directory).expect("the test directory can be removed");
    Ok(())
}

#[test]
fn wrong_arguments_have_the_messages_of_duckdb() -> Result<()> {
    let mut c = indexed(", layered_search=true")?;
    for (sql, message) in [
        (
            "FROM fts_main_docs.search_layered_bm25('fox', query_mode := 'wrong')",
            "Invalid Input Error: query_mode must be one of standard, autocomplete, phrase, phrase_prefix, near, wildcard, or regex",
        ),
        (
            "FROM fts_main_docs.search_layered_bm25('[', query_mode := 'regex')",
            "Invalid Input Error: regex pattern contains an invalid character class",
        ),
        (
            "FROM fts_main_docs.search_layered_bm25('fox', fields := 'nope')",
            "Invalid Input Error: fields contains unknown field: nope",
        ),
        (
            "FROM fts_main_docs.search_layered_bm25_query('{\"query\": 5}')",
            "Invalid Input Error: query leaf must contain a string query",
        ),
        (
            "PRAGMA create_fts_index('docs', 'id', 'nope', overwrite=true)",
            "Catalog Error: Table 'main.docs' does not have a column named 'nope'!",
        ),
        (
            "PRAGMA create_fts_index('docs', 'id', 'body', overwrite=true, tokenizer='nope')",
            "Invalid Input Error: Unrecognized tokenizer 'nope'. Supported tokenizers are: ['regex', 'opensearch_standard']",
        ),
        (
            "PRAGMA create_fts_index('docs', 'title', 'body', overwrite=true, incremental=true)",
            "Invalid Input Error: incremental FTS indexes require the document id column to be NOT NULL",
        ),
    ] {
        assert_eq!(error(&mut c, sql), message, "{sql}");
    }
    Ok(())
}

#[test]
fn the_helper_functions_can_be_called() -> Result<()> {
    let mut c = Database::open_in_memory()?.connect()?;
    c.query("LOAD fts")?;
    for (sql, expected) in [
        (
            "SELECT array_to_string(fts_tokenize_opensearch_standard('Na\u{ef}ve caf\u{e9}''s 3.14 \u{6771}\u{4eac} don''t e-mail'), ' ')",
            "Na\u{ef}ve caf\u{e9}'s 3.14 \u{6771} \u{4eac} don't e mail",
        ),
        (
            "SELECT unnest(fts_analyze_pattern('ab*cde?', 'wildcard'))",
            "ab.*cde.|prefix|ab|NULL",
        ),
        ("SELECT fts_near_tf([1, 5, 9], [1, 1, 2], 2, 4)", "1"),
        ("SELECT stem('connections', 'english')", "connect"),
    ] {
        assert_eq!(rows(&mut c, sql)?, [expected], "{sql}");
    }
    Ok(())
}
