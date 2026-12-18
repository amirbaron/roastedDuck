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
