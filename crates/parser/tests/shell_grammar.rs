//! The shell extension must never change another connection's parser.
use roastedduck_parser::{ParserOptions, parse, parse_with_options};

#[test]
fn shell_grammar_is_opt_in_and_does_not_accept_implicit_aliases() {
    let options = ParserOptions {
        shell_grammar: true,
        ..ParserOptions::default()
    };
    for query in ["1 + 1", "s.t", "[1, 2][1]", "x: 1, 2 AS y"] {
        assert!(parse(query).is_err(), "{query}");
        let statements = parse_with_options(query, &options).unwrap();
        assert_eq!(statements.len(), 1);
        assert!(parse(query).is_err(), "{query}");
    }
    for query in ["1 + 1 foo", "typo 42", "t, 1", "a.b.c.d"] {
        assert!(parse_with_options(query, &options).is_err(), "{query}");
    }
    let mixed = parse_with_options("SELECT 1; 2 + 2; SELECT 3", &options).unwrap();
    assert_eq!(mixed.len(), 3);
}

#[test]
fn cursor_rereads_grammar_and_keeps_statement_boundaries() {
    use roastedduck_parser::peg::StatementCursor;
    let sql = ";;SELECT ';' AS x;;; /* ; */ 2+2; -- trailing";
    let mut cursor = StatementCursor::new(sql.into()).unwrap();
    let normal = ParserOptions::default();
    let first = cursor.next_statement(&normal).unwrap().unwrap();
    assert_eq!(first.query.as_bytes(), b"SELECT ';' AS x;;;");
    let shell = ParserOptions {
        shell_grammar: true,
        ..normal
    };
    let second = cursor.next_statement(&shell).unwrap().unwrap();
    assert_eq!(second.query.as_bytes(), b" /* ; */ 2+2; -- trailing");
    assert_eq!(second.location, 0);
    assert_eq!(second.length as usize, second.query.len());
    assert!(cursor.next_statement(&normal).unwrap().is_none());
}

#[test]
fn cursor_reports_a_later_syntax_error_only_once() {
    let mut cursor = roastedduck_parser::peg::StatementCursor::new("SELECT 1; SELECT FROM;".into()).unwrap();
    let options = ParserOptions::default();
    assert!(cursor.next_statement(&options).unwrap().is_some());
    assert!(cursor.next_statement(&options).is_err());
    assert!(cursor.next_statement(&options).unwrap().is_none());
}
