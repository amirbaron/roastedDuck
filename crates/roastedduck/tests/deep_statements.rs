//! Deep statements on a small caller stack (Rust's 2 MiB thread default, tokio's, or
//! 512 KiB here) answer as C++ DuckDB 2.0.1 does, with their result or the
//! `max_expression_depth` error, instead of aborting the process: binding, planning,
//! optimizing, executing and dropping a statement deeper than the caller's stack holds run on
//! a stack of their own. The expected answers are C++ 2.0.1's.
#![allow(clippy::unwrap_used)]

use roastedduck::{Connection, Database};

const SMALL_STACK: usize = 512 * 1024;
const DEPTH_ERROR: &str = "Max expression depth limit of 1000 exceeded";

/// Runs `test` with a fresh connection on a thread with a 512 KiB stack.
fn on_small_stack(test: impl FnOnce(&mut Connection) + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(SMALL_STACK)
        .spawn(move || {
            let database = Database::open_in_memory().unwrap();
            let mut connection = database.connect().unwrap();
            test(&mut connection);
        })
        .unwrap()
        .join()
        .unwrap();
}

/// The first value of `sql`'s result, as text.
fn value(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap();
    result.value(0, 0).to_varchar().unwrap().to_string()
}

fn error(connection: &mut Connection, sql: &str) -> String {
    connection.query(sql).map(|_| ()).unwrap_err().to_string()
}

#[test]
fn deep_case_expressions() {
    on_small_stack(|connection| {
        let case = |n: usize| format!("SELECT {}1{}", "CASE WHEN true THEN ".repeat(n), " END".repeat(n));
        let case_else = |n: usize| {
            format!(
                "SELECT {}1{}",
                "CASE WHEN false THEN 0 ELSE ".repeat(n),
                " END".repeat(n)
            )
        };
        assert_eq!(value(connection, &case(400)), "1");
        assert_eq!(value(connection, &case_else(400)), "1");
        assert!(error(connection, &case(999)).contains(DEPTH_ERROR));
    });
}

#[test]
fn deep_subqueries() {
    on_small_stack(|connection| {
        let subquery = |n: usize| format!("SELECT {}1{}", "(SELECT ".repeat(n), ")".repeat(n));
        // Planning nested scalar subqueries takes time exponential in their depth (twice as
        // long per level from about 20 levels): 16 are deep enough for a stack of their own.
        assert_eq!(value(connection, &subquery(16)), "1");
        // The binder counts several levels for each subquery.
        assert!(error(connection, &subquery(190)).contains(DEPTH_ERROR));
        let nested_from = |n: usize| {
            format!(
                "SELECT * FROM {}(SELECT 1){}",
                "(SELECT * FROM ".repeat(n),
                ")".repeat(n)
            )
        };
        assert_eq!(value(connection, &nested_from(150)), "1");
    });
}

#[test]
fn deep_operator_chains() {
    on_small_stack(|connection| {
        assert_eq!(
            value(connection, &format!("SELECT 1{}", " + 1".repeat(990))),
            "991"
        );
        assert_eq!(
            value(connection, &format!("SELECT {}true", "NOT ".repeat(990))),
            "true"
        );
        assert_eq!(value(connection, &format!("SELECT {}1", "- ".repeat(990))), "1");
        assert_eq!(
            value(
                connection,
                &format!("SELECT length('a'{})", " || 'a'".repeat(900))
            ),
            "901"
        );
        assert_eq!(
            value(connection, &format!("SELECT 1{}", "::INTEGER".repeat(990))),
            "1"
        );
        assert_eq!(
            value(connection, &format!("SELECT true{}", " AND true".repeat(100_000))),
            "true"
        );
        assert!(error(connection, &format!("SELECT 1{}", " + 1".repeat(5_000))).contains(DEPTH_ERROR));
    });
}

#[test]
fn deep_function_calls() {
    on_small_stack(|connection| {
        let call = |function: &str, n: usize| {
            format!("SELECT {}1{}", format!("{function}(").repeat(n), ")".repeat(n))
        };
        assert_eq!(value(connection, &call("abs", 900)), "1");
        assert_eq!(value(connection, &call("coalesce", 900)), "1");
        // (Rendering a value nested 900 deep is the client's own recursion: not done here.)
        let list = format!("SELECT {}1{} IS NOT NULL", "[".repeat(900), "]".repeat(900));
        assert_eq!(value(connection, &list), "true");
        assert!(error(connection, &call("abs", 2_000)).contains(DEPTH_ERROR));
    });
}

#[test]
fn deep_and_long_in_lists() {
    on_small_stack(|connection| {
        let chain = |n: usize| format!("SELECT {}1{}", "1 IN (".repeat(n), ")".repeat(n));
        assert_eq!(value(connection, &chain(900)), "true");
        let nested = |n: usize| format!("SELECT 1 IN {}(1){}", "(SELECT 1 IN ".repeat(n), ")".repeat(n));
        assert_eq!(value(connection, &nested(60)), "true");
        assert!(error(connection, &nested(190)).contains(DEPTH_ERROR));
        let long = (0..100_000).map(|i| i.to_string()).collect::<Vec<_>>().join(", ");
        assert_eq!(value(connection, &format!("SELECT 99999 IN ({long})")), "true");
    });
}

#[test]
fn long_and_deep_union_chains() {
    on_small_stack(|connection| {
        let chain = format!(
            "SELECT count(*) FROM (SELECT 1{})",
            " UNION ALL SELECT 1".repeat(20_000)
        );
        assert_eq!(value(connection, &chain), "20001");
        let distinct = format!(
            "SELECT count(*) FROM (SELECT 1{})",
            " UNION SELECT 1".repeat(5_000)
        );
        assert_eq!(value(connection, &distinct), "1");
        let nested = |n: usize| {
            format!(
                "SELECT count(*) FROM {}(SELECT 1){}",
                "(SELECT 1 UNION ALL SELECT * FROM ".repeat(n),
                ")".repeat(n)
            )
        };
        assert_eq!(value(connection, &nested(150)), "151");
    });
}

fn case(n: usize) -> String {
    format!("SELECT {}1{}", "CASE WHEN true THEN ".repeat(n), " END".repeat(n))
}

#[test]
fn deep_statements_serialized_as_json() {
    on_small_stack(|connection| {
        // The reviewer's case: 190 nested subqueries serialized as JSON.
        let subqueries = format!("SELECT {}1{}", "(SELECT ".repeat(190), ")".repeat(190));
        let json = format!("SELECT json_serialize_sql('{subqueries}') IS NOT NULL");
        assert_eq!(value(connection, &json), "true");
        let json = format!("SELECT length(json_serialize_sql('{}')) > 0", case(990));
        assert_eq!(value(connection, &json), "true");
    });
}

#[test]
fn deep_prepared_statements() {
    on_small_stack(|connection| {
        // A prepared statement binds again when it runs, and so does EXECUTE.
        let prepared = connection.prepare(case(600)).unwrap();
        let parameters = roastedduck_common::CaseInsensitiveMap::<roastedduck::Value>::new();
        let result = connection
            .execute_prepared(&prepared, &parameters, false)
            .unwrap();
        drop(result);
        connection
            .query(format!("PREPARE deep AS {}", case(600)))
            .unwrap();
        assert_eq!(value(connection, "EXECUTE deep"), "1");
    });
}

#[test]
fn deep_pending_queries() {
    on_small_stack(|connection| {
        // A pending (streaming) query of a deep statement runs to completion where it starts.
        let statement = connection.parse_statements(&case(600)).unwrap().remove(0);
        let query = statement.query.clone();
        let pending = connection.pending_query(&query, statement, true).unwrap();
        let result = connection.execute_pending(&pending).unwrap();
        drop(result);
    });
}
