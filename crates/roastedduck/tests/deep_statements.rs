//! Deep statements on a small caller stack (Rust's 2 MiB thread default, tokio's, or
//! 512 KiB here) answer as C++ DuckDB 2.0.1 does, with their result or the
//! `max_expression_depth` error, instead of aborting the process: binding, planning,
//! optimizing, executing and dropping a statement deeper than the caller's stack holds run on
//! a stack of their own. The expected answers are C++ 2.0.1's.
#![allow(clippy::unwrap_used)]

use std::fmt::Write as _;

use roastedduck::{Connection, Database, Streaming};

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
    result.value(0, 0).to_varchar().unwrap().clone()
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

/// A column type is bound as a TYPE expression, one binder level per nested type, as in a
/// cast or `CREATE TYPE`: `CREATE TABLE` and `ALTER TABLE ADD COLUMN` allow 993 levels and
/// refuse 994, as C++ 2.0.1 does.
#[test]
fn deep_column_types() {
    on_small_stack(|connection| {
        let structs = |n: usize| format!("{}INT{}", "STRUCT(a ".repeat(n), ")".repeat(n));
        let lists = |n: usize| format!("INT{}", "[]".repeat(n));
        for ty in [structs(993), lists(993)] {
            connection.query(format!("CREATE TABLE t(x {ty})")).unwrap();
            connection
                .query(format!("ALTER TABLE t ADD COLUMN y {ty}"))
                .unwrap();
            connection.query("DROP TABLE t").unwrap();
        }
        connection.query("CREATE TABLE t(i INT)").unwrap();
        for ty in [structs(994), lists(994)] {
            assert!(error(connection, &format!("CREATE TABLE u(x {ty})")).contains(DEPTH_ERROR));
            assert!(error(connection, &format!("ALTER TABLE t ADD COLUMN x {ty}")).contains(DEPTH_ERROR));
        }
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

/// While the NOTs of a chain are transformed, before their operand, each counts as a level
/// of the transformer's depth (DuckDB's `NotExpression` chain rule): 999 under a function
/// call and a lambda exceed it, a parser error as in C++ 2.0.1; 998 are the binder's error.
#[test]
fn not_chains_in_lambdas() {
    on_small_stack(|connection| {
        let filter = |n: usize| {
            format!(
                "SELECT list_filter([1, 2], lambda x: {}(x > 1))",
                "NOT ".repeat(n)
            )
        };
        assert_eq!(value(connection, &filter(980)), "[2]");
        let binder = error(connection, &filter(998));
        assert!(
            binder.starts_with("Binder Error: ") && binder.contains(DEPTH_ERROR),
            "{binder}"
        );
        let parser = error(connection, &filter(999));
        assert!(
            parser.starts_with("Parser Error: ") && parser.contains(DEPTH_ERROR),
            "{parser}"
        );
    });
}

/// A column reference in a select list is bound by the base expression binder, as a level of
/// its depth (`BaseSelectBinder::BindColumnRef`), and a lambda parameter is bound again as
/// its reference: the depth errors come where C++ 2.0.1's do.
#[test]
fn column_references_are_binder_levels() {
    on_small_stack(|connection| {
        let transforms = |n: usize| {
            format!(
                "SELECT {}[1]{}",
                "list_transform(".repeat(n),
                ", lambda x: x + 1)".repeat(n)
            )
        };
        assert_eq!(value(connection, &transforms(991)), "[992]");
        assert!(error(connection, &transforms(992)).contains(DEPTH_ERROR));
        connection.query("CREATE TABLE t AS SELECT true AS b").unwrap();
        let nots = |n: usize| format!("SELECT {}b FROM t", "NOT ".repeat(n));
        assert_eq!(value(connection, &nots(993)), "false");
        assert!(error(connection, &nots(994)).contains(DEPTH_ERROR));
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

/// Statements of the legacy parser (`SET enable_legacy_parser = true`) carry the same depth
/// measure as the PEG parser's, and its transformer grows the stack where it recurses.
#[test]
fn deep_statements_of_the_legacy_parser() {
    on_small_stack(|connection| {
        connection.query("SET enable_legacy_parser = true").unwrap();
        assert_eq!(value(connection, &case(400)), "1");
        let brackets = format!("SELECT {}1{}", "(".repeat(400), ")".repeat(400));
        assert_eq!(value(connection, &brackets), "1");
        let union = format!(
            "SELECT count(*) FROM (SELECT 1{})",
            " UNION ALL SELECT 1".repeat(5_000)
        );
        assert_eq!(value(connection, &union), "5001");
        // Array bounds nest the type in a loop of the transformer; the measure counts them.
        let lists = format!("SELECT NULL::INT{} IS NULL", "[]".repeat(900));
        assert_eq!(value(connection, &lists), "true");
        assert!(error(connection, &case(999)).contains(DEPTH_ERROR));
    });
}

/// A JSON document nests as deep as its text, which only its values tell: the walks of
/// `json_structure` and `json_transform` grow the stack at every level, and a structure is
/// taken apart without recursing. C++ 2.0.1 answers these on 512 KiB.
#[test]
fn deep_json_documents() {
    on_small_stack(|connection| {
        let array = |n: usize| format!("{}1{}", "[".repeat(n), "]".repeat(n));
        let structure = |n: usize| format!("SELECT length(json_structure('{}')::VARCHAR)", array(n));
        assert_eq!(value(connection, &structure(900)), "1809");
        assert_eq!(value(connection, &structure(5_000)), "10009");
        let object = format!(
            "SELECT json_structure('{}1{}') IS NOT NULL",
            "{\"a\":".repeat(5_000),
            "}".repeat(5_000)
        );
        assert_eq!(value(connection, &object), "true");
        let transform = format!(
            "SELECT json_transform('{}', '{}\"INTEGER\"{}') IS NOT NULL",
            array(900),
            "[".repeat(900),
            "]".repeat(900)
        );
        assert_eq!(value(connection, &transform), "true");
    });
}

/// A client casts result values to text outside any plan (the shell renders every column
/// that way): a nested value is cast on the stack its type takes. C++ 2.0.1's shell renders
/// a 400-deep struct on 512 KiB.
#[test]
fn deep_values_cast_for_clients() {
    on_small_stack(|connection| {
        // (Binding a struct literal takes time cubic in its depth, in C++ 2.0.1 too.)
        let n = 400;
        let literal = format!("SELECT {}1{} AS s", "{'a': ".repeat(n), "}".repeat(n));
        let result = connection.query(&literal).unwrap();
        let vector = roastedduck::Vector::constant(&result.value(0, 0)).unwrap();
        let text = connection
            .cast_vector(&vector, &roastedduck::LogicalType::VARCHAR, 1)
            .unwrap();
        assert_eq!(text.string_bytes(0).len(), 7 * n + 1);
    });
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
            .execute_prepared(&prepared, &parameters, Streaming::Off)
            .unwrap();
        drop(result);
        connection
            .query(format!("PREPARE deep AS {}", case(600)))
            .unwrap();
        assert_eq!(value(connection, "EXECUTE deep"), "1");
    });
}

/// A pending, streaming query stays streaming on a small stack, however deep: every step
/// of its plan (starting it, each fetched chunk, dropping it) runs on a segment of the
/// caller's stack that holds it (re-review 2, R5: round 3 materialized such results).
#[test]
fn deep_pending_queries() {
    fn streamed_rows(connection: &mut Connection, sql: &str) -> u64 {
        let statement = connection.extract_statements(sql).unwrap().remove(0);
        let query = statement.query.clone();
        let pending = connection
            .pending_query(&query, statement, Streaming::ToTheEnd)
            .unwrap();
        let roastedduck::QueryResult::Stream(stream) = connection.execute_pending(&pending).unwrap() else {
            panic!("{sql}: the result is not streamed");
        };
        let mut rows = 0;
        while let Some(chunk) = connection.fetch(&stream).unwrap() {
            rows += chunk.len() as u64;
        }
        rows
    }
    for stack in [SMALL_STACK, 1024 * 1024, DEFAULT_THREAD_STACK] {
        on_stack(stack, |connection| {
            let nested = |k: usize| {
                format!(
                    "SELECT * FROM {}(SELECT range AS a, range * 2 AS b FROM range(300000)){}",
                    "(SELECT * FROM ".repeat(k),
                    ")".repeat(k)
                )
            };
            for k in [0, 10, 40] {
                assert_eq!(streamed_rows(connection, &nested(k)), 300_000, "{k}");
            }
            let deep_case = format!(
                "SELECT {}range{} FROM range(300000)",
                "CASE WHEN true THEN ".repeat(600),
                " END".repeat(600)
            );
            assert_eq!(streamed_rows(connection, &deep_case), 300_000);
            // A stream closed before its end drops the plan on its stack too.
            let statement = connection.extract_statements(&nested(40)).unwrap().remove(0);
            let query = statement.query.clone();
            let pending = connection
                .pending_query(&query, statement, Streaming::ToTheEnd)
                .unwrap();
            let roastedduck::QueryResult::Stream(stream) = connection.execute_pending(&pending).unwrap()
            else {
                panic!("not streamed");
            };
            assert!(connection.fetch(&stream).unwrap().is_some());
            connection.close_query(stream.id());
        });
    }
}

const DEFAULT_THREAD_STACK: usize = 2 * 1024 * 1024;

/// Runs `test` with a fresh connection on a thread with a stack of `size` bytes.
fn on_stack(size: usize, test: impl FnOnce(&mut Connection) + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(size)
        .spawn(move || {
            let database = Database::open_in_memory().unwrap();
            let mut connection = database.connect().unwrap();
            test(&mut connection);
        })
        .unwrap()
        .join()
        .unwrap();
}

/// `item` written for each number of `range`, one after the other.
fn each(range: std::ops::RangeInclusive<usize>, item: impl Fn(&mut String, usize)) -> String {
    let mut text = String::new();
    for i in range {
        item(&mut text, i);
    }
    text
}

/// Runs the statements of `script` (one per line) and returns the first value of the last
/// one's result, or its error.
fn last(connection: &mut Connection, script: &str) -> String {
    let mut statements: Vec<&str> = script.lines().filter(|line| !line.trim().is_empty()).collect();
    let final_statement = statements.pop().unwrap();
    for statement in statements {
        connection.query(statement).unwrap();
    }
    match connection.query(final_statement) {
        Ok(result) => result.value(0, 0).to_varchar().unwrap().clone(),
        Err(error) => error.to_string(),
    }
}

/// Statements whose parse is shallow but whose binding expands views, table macros and
/// CTEs, which binding measures as it goes (the stack grows at its recursion points).
#[test]
fn binder_expansions() {
    for stack in [SMALL_STACK, DEFAULT_THREAD_STACK] {
        on_stack(stack, |connection| {
            let views = each(1..=400, |text, i| {
                let _ = writeln!(text, "CREATE VIEW v{i} AS SELECT a FROM v{}", i - 1);
            });
            let views = format!("CREATE VIEW v0 AS SELECT 1 a\n{views}SELECT * FROM v400");
            assert_eq!(last(connection, &views), "1");
            let macros = each(1..=400, |text, i| {
                let _ = writeln!(text, "CREATE MACRO tm{i}() AS TABLE SELECT * FROM tm{}()", i - 1);
            });
            let macros = format!("CREATE MACRO tm0() AS TABLE SELECT 1 a\n{macros}SELECT * FROM tm400()");
            assert_eq!(last(connection, &macros), "1");
            let ctes = |n: usize| {
                let ctes = each(1..=n, |text, i| {
                    let _ = write!(text, ", c{i} AS (SELECT a FROM c{})", i - 1);
                });
                format!("WITH c0 AS (SELECT 1 a){ctes} SELECT * FROM c{n}")
            };
            assert_eq!(value(connection, &ctes(400)), "1");
            assert!(error(connection, &ctes(999)).contains(DEPTH_ERROR));
        });
    }
}

/// Statements that parse flat into a deep plan: set operation chains, join chains,
/// conjunctions of subqueries. The bound plan is measured before it is optimized and run.
#[test]
fn flat_statements_with_deep_plans() {
    for stack in [SMALL_STACK, DEFAULT_THREAD_STACK] {
        on_stack(stack, |connection| {
            let intersect = format!("SELECT 1{}", " INTERSECT SELECT 1".repeat(400));
            assert_eq!(value(connection, &intersect), "1");
            let except = format!("SELECT 1{}", " EXCEPT SELECT 2".repeat(400));
            assert_eq!(value(connection, &except), "1");
            let joins = |n: usize| {
                let joins = each(1..=n, |text, i| {
                    let _ = write!(text, " JOIN range(1) t{i} ON true");
                });
                format!("SELECT count(*) FROM range(1) t0{joins}")
            };
            assert_eq!(value(connection, &joins(400)), "1");
            assert!(error(connection, &joins(999)).contains(DEPTH_ERROR));
            let using = each(1..=200, |text, i| {
                let _ = write!(text, " JOIN (SELECT 1 a) t{i} USING (a)");
            });
            assert_eq!(
                value(
                    connection,
                    &format!("SELECT count(*) FROM (SELECT 1 a) t0{using}")
                ),
                "1"
            );
            let exists = vec!["EXISTS (SELECT 1)"; 401].join(" AND ");
            assert_eq!(value(connection, &format!("SELECT {exists}")), "true");
        });
    }
}

/// Statements whose parse tree is flat but whose parsed form nests: a join chain is one
/// table reference per table, which storing a view, copying a prepared statement and
/// dropping the statement recurse along; `INT[][]...` is one type per bracket pair.
#[test]
fn flat_parses_that_nest() {
    on_small_stack(|connection| {
        let joins = |n: usize| {
            let joins = each(1..=n, |text, i| {
                let _ = write!(text, " JOIN range(1) t{i} ON true");
            });
            format!("SELECT count(*) AS c FROM range(1) t0{joins}")
        };
        connection
            .query(format!("CREATE VIEW vj AS {}", joins(990)))
            .unwrap();
        assert_eq!(value(connection, "SELECT * FROM vj"), "1");
        assert!(error(connection, &format!("CREATE VIEW vk AS {}", joins(999))).contains(DEPTH_ERROR));
        connection.query(format!("PREPARE p AS {}", joins(990))).unwrap();
        assert_eq!(value(connection, "EXECUTE p"), "1");
        let commas = each(1..=990, |text, i| {
            let _ = write!(text, ", range(1) t{i}");
        });
        connection
            .query(format!(
                "CREATE TABLE tc AS SELECT count(*) AS c FROM range(1) t0{commas}"
            ))
            .unwrap();
        assert_eq!(value(connection, "SELECT * FROM tc"), "1");
        let lists = format!("SELECT NULL::INT{} IS NULL", "[]".repeat(800));
        assert_eq!(value(connection, &lists), "true");
    });
}

/// Views and macros whose stored bodies nest deeply: expanding one copies, binds and drops
/// the body on a stack sized to its measured depth.
#[test]
fn deep_view_and_macro_bodies() {
    on_small_stack(|connection| {
        let body = "CASE WHEN true THEN ".repeat(400) + "1" + &" END".repeat(400);
        connection
            .query(format!("CREATE VIEW dv AS SELECT {body} AS c"))
            .unwrap();
        assert_eq!(value(connection, "SELECT * FROM dv"), "1");
        connection
            .query(format!("CREATE MACRO tb() AS TABLE SELECT {body} AS c"))
            .unwrap();
        assert_eq!(value(connection, "SELECT * FROM tb()"), "1");
        let body = "CASE WHEN true THEN ".repeat(400) + "x" + &" END".repeat(400);
        connection.query(format!("CREATE MACRO mb(x) AS {body}")).unwrap();
        assert_eq!(value(connection, "SELECT mb(1)"), "1");
    });
}

/// A cast's type is bound as a TYPE expression, one level of the binder's depth per nested
/// type or constant parameter, from the depth of the expression binder (2.0.1's thresholds:
/// 994 nested lists at the top, 981 two subqueries down).
#[test]
fn deeply_nested_types_reach_the_depth_limit() {
    on_stack(8 * 1024 * 1024, |connection| {
        let lists = |n: usize| format!("NULL::INT{}", "[]".repeat(n));
        assert_eq!(
            value(connection, &format!("SELECT {} IS NULL", lists(993))),
            "true"
        );
        assert!(error(connection, &format!("SELECT {} IS NULL", lists(994))).contains(DEPTH_ERROR));
        let nested = |n: usize| format!("SELECT (SELECT (SELECT {} IS NULL) IS NULL)", lists(n));
        assert_eq!(value(connection, &nested(980)), "false");
        assert!(error(connection, &nested(981)).contains(DEPTH_ERROR));
        let decimals = |n: usize| format!("SELECT NULL::STRUCT(a DECIMAL(10, 2)){} IS NULL", "[]".repeat(n));
        assert_eq!(value(connection, &decimals(991)), "true");
        assert!(error(connection, &decimals(992)).contains(DEPTH_ERROR));
    });
}

/// DuckDB's recursion checks for macros: a table macro that expands itself
/// (`Binder::AddBoundTableMacro`), and the depth of nested scalar macros (`BindMacro`'s
/// `StackCheck(*expr, 3)`), which make a chain of 249 macros fail where 2.0.1 does.
#[test]
fn recursive_and_nested_macros() {
    on_small_stack(|connection| {
        for statement in [
            "CREATE MACRO u(x) AS TABLE SELECT 1 a",
            "CREATE MACRO t(x) AS TABLE SELECT * FROM u(x)",
            "CREATE OR REPLACE MACRO u(x) AS TABLE SELECT * FROM t(x)",
        ] {
            connection.query(statement).unwrap();
        }
        assert_eq!(
            error(connection, "SELECT * FROM t(1)"),
            "Binder Error: infinite recursion detected: attempting to recursively expand table macro \"t\"\n\n\
             LINE 1: SELECT * FROM t(1)\n                      ^^^^"
        );
        connection.query("CREATE MACRO m0(x) AS x + 1").unwrap();
        for i in 1..249 {
            connection
                .query(format!("CREATE MACRO m{i}(x) AS m{}(x)", i - 1))
                .unwrap();
        }
        assert!(error(connection, "CREATE MACRO m249(x) AS m248(x)").contains(DEPTH_ERROR));
        assert_eq!(value(connection, "SELECT m200(1)"), "2");
        assert!(error(connection, "SELECT m248(1)").contains(DEPTH_ERROR));
    });
}

/// Deep expressions over a table scanned in parallel: the pipeline tasks run on the
/// scheduler's workers, whose stacks hold what the plan's measure asks for (re-review 2, R2:
/// workers had 2 MiB stacks, and `sum(r + r + ...)` of 800 terms aborted on the default
/// 8 MiB main thread where C++ answers). With one thread, the caller runs them.
#[test]
fn deep_expressions_run_by_worker_threads() {
    on_stack(DEFAULT_THREAD_STACK, |connection| {
        // Two row groups, so two scan tasks.
        connection
            .query("CREATE TABLE big AS SELECT range AS r FROM range(130000)")
            .unwrap();
        let plus = format!("SELECT sum({}) FROM big", vec!["r"; 800].join(" + "));
        let case = format!(
            "SELECT sum({}r{}) FROM big",
            "CASE WHEN r >= 0 THEN ".repeat(900),
            " END".repeat(900)
        );
        for threads in ["4", "1"] {
            connection.query(format!("SET threads = {threads}")).unwrap();
            assert_eq!(value(connection, &plus), "6759948000000", "{threads}");
            assert_eq!(value(connection, &case), "8449935000", "{threads}");
        }
    });
}

/// A lambda's body is no child of its call, but the plan copies, runs and drops it with
/// the call: the plan's measure counts it (re-review 2, R4: a scalar macro whose body holds
/// a 200-level lambda aborted on 512 KiB, where the same body written inline answered).
#[test]
fn deep_lambdas_in_macros() {
    on_small_stack(|connection| {
        for n in [200, 400] {
            let body = format!("{}x{}", "(".repeat(n), " + 1)".repeat(n));
            connection
                .query(format!(
                    "CREATE OR REPLACE MACRO lm(l) AS list_transform(l, lambda x: {body})"
                ))
                .unwrap();
            assert_eq!(
                value(connection, "SELECT lm([1, 2])"),
                format!("[{}, {}]", n + 1, n + 2)
            );
            assert_eq!(
                value(
                    connection,
                    "SELECT lm([r]) FROM range(3) t(r) ORDER BY r DESC LIMIT 1"
                ),
                format!("[{}]", n + 2)
            );
        }
    });
}

/// Deep stored objects (a view of 400 nested subqueries, a 400-deep CASE in a view and in a
/// macro, a 400-deep CHECK, DEFAULT, generated column and index key, a 900-deep STRUCT
/// column) are opened (WAL replay, then a checkpoint's load), committed, checkpointed,
/// listed by `duckdb_views()`/`duckdb_tables()` and exported on a 512 KiB thread, as C++
/// 2.0.1 does (re-review 2, R3), and so are rows of the STRUCT column: reading and writing
/// them grows the stack at every object, and copying, rendering and dropping an entry's
/// trees, and logging, replaying and checkpointing a table's nested values, run on the
/// stack they take.
#[test]
fn deep_stored_objects_on_small_stacks() {
    let dir = std::env::temp_dir().join(format!("roastedduck-deep-stored-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("deep.db").to_string_lossy().into_owned();
    let n = 400;
    let subqueries = format!(
        "SELECT * FROM {}(SELECT 1 a){}",
        "(SELECT * FROM ".repeat(n),
        ") s".repeat(n)
    );
    let case = format!("{}1{}", "CASE WHEN true THEN ".repeat(n), " END".repeat(n));
    let case_x = format!("{}a{}", "CASE WHEN true THEN ".repeat(n), " END".repeat(n));
    let nested_sum = format!("a{}{}", " + (a".repeat(n), ")".repeat(n));
    // A column type nests as deep as `max_expression_depth` lets a statement write it.
    let struct_type = format!("{}INT{}", "STRUCT(a ".repeat(900), ")".repeat(900));
    let creates = [
        format!("CREATE VIEW v_subq AS {subqueries}"),
        format!("CREATE VIEW v_case AS SELECT {case} AS c"),
        format!("CREATE MACRO m_case(a) AS {case_x}"),
        format!("CREATE TABLE t_struct(x {struct_type})"),
        format!("CREATE TABLE t_check(a INT CHECK ({nested_sum} > 0))"),
        format!(
            "CREATE TABLE t_default(a INT DEFAULT ({}), b INT)",
            nested_sum.replace('a', "1")
        ),
        format!("CREATE TABLE t_generated(a INT, b AS ({nested_sum}))"),
        format!("CREATE TABLE t_index(a INT); CREATE INDEX t_index_key ON t_index(({nested_sum}))"),
    ];
    // Created on a large stack, left in the WAL.
    let (open_path, statements) = (path.clone(), creates.clone());
    on_stack(64 * 1024 * 1024, move |_| {
        let database = Database::open(&open_path, &roastedduck::Config::default()).unwrap();
        let mut connection = database.connect().unwrap();
        connection.query("PRAGMA disable_checkpoint_on_shutdown").unwrap();
        for statement in statements {
            connection.query(statement).unwrap();
        }
    });
    let check = |connection: &mut Connection| {
        assert_eq!(value(connection, "SELECT count(*) FROM v_subq"), "1");
        assert_eq!(value(connection, "SELECT * FROM v_case"), "1");
        assert_eq!(value(connection, "SELECT m_case(1)"), "1");
        connection.query("INSERT INTO t_check VALUES (1)").unwrap();
        connection.query("INSERT INTO t_default (b) VALUES (1)").unwrap();
        assert_eq!(value(connection, "SELECT max(a) FROM t_default"), "401");
        connection
            .query("INSERT INTO t_generated (a) VALUES (1)")
            .unwrap();
        assert_eq!(value(connection, "SELECT max(b) FROM t_generated"), "401");
        connection.query("INSERT INTO t_index VALUES (1)").unwrap();
        // The commit logs the nested value.
        connection.query("INSERT INTO t_struct VALUES (NULL)").unwrap();
        assert!(
            value(
                connection,
                "SELECT sum(length(sql)) FROM (SELECT sql FROM duckdb_views() WHERE NOT internal \
                 UNION ALL SELECT sql FROM duckdb_tables())"
            )
            .parse::<u64>()
            .unwrap()
                > 10_000
        );
    };
    let (open_path, export) = (path.clone(), dir.join("export").to_string_lossy().into_owned());
    let deep_view = format!("CREATE VIEW v_subq2 AS {subqueries}");
    on_stack(SMALL_STACK, move |_| {
        // Replays the WAL.
        let database = Database::open(&open_path, &roastedduck::Config::default()).unwrap();
        let mut connection = database.connect().unwrap();
        check(&mut connection);
        connection.query(format!("EXPORT DATABASE '{export}'")).unwrap();
        // Logged by the commit, then written by the checkpoint.
        connection.query(&deep_view).unwrap();
        connection.query("CHECKPOINT").unwrap();
        drop(connection);
        drop(database);
        // Loads the checkpoint, then checkpoints the rows the checks committed when it is
        // closed.
        let database = Database::open(&open_path, &roastedduck::Config::default()).unwrap();
        let mut connection = database.connect().unwrap();
        check(&mut connection);
        connection.query("DROP VIEW v_subq").unwrap();
        connection.query("INSERT INTO t_struct VALUES (NULL)").unwrap();
        drop(connection);
        drop(database);
        // Replays the nested rows the last commit logged.
        let database = Database::open(&open_path, &roastedduck::Config::default()).unwrap();
        let mut connection = database.connect().unwrap();
        connection.query("PRAGMA disable_checkpoint_on_shutdown").unwrap();
        connection.query("INSERT INTO t_struct VALUES (NULL)").unwrap();
        drop(connection);
        drop(database);
        let database = Database::open(&open_path, &roastedduck::Config::default()).unwrap();
        let mut connection = database.connect().unwrap();
        assert_eq!(value(&mut connection, "SELECT count(*) FROM t_struct"), "4");
    });
    let _ = std::fs::remove_dir_all(&dir);
}
