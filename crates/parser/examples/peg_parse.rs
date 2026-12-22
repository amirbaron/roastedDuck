//! Parses SQL with the PEG parser and prints the statements, or with `--tree` the parse
//! result tree of each statement, or with `--legacy` the legacy parser's statements.
//!
//! ```text
//! cargo run -p roastedduck-parser --example peg_parse -- [--tree|--legacy] "SELECT 1"
//! ```

use std::fmt::Write as _;

use roastedduck_parser::peg::compiled_grammar::CompiledGrammar;
use roastedduck_parser::peg::matcher::MatcherResult;
use roastedduck_parser::peg::matcher_stack::{MatchContext, MatchMode, execute};
use roastedduck_parser::peg::parse_result::{ParseResult, ParseResultArena, ParseResultKind};

fn print_tree(result: &ParseResult, indent: usize, out: &mut String) {
    let pad = "  ".repeat(indent);
    let rule = if result.rule.is_some() { "*" } else { "" };
    let collapsed = if result.collapsed.get() { " (collapsed)" } else { "" };
    let _ = write!(
        out,
        "{pad}{}{rule} {:?} @{:?}+{:?}{collapsed}",
        result.name,
        result.result_type(),
        result.offset,
        result.length
    );
    match &result.kind {
        ParseResultKind::List(children) | ParseResultKind::Repeat(children) => {
            out.push('\n');
            for child in *children {
                print_tree(child, indent + 1, out);
            }
        }
        ParseResultKind::Optional(child) => {
            out.push('\n');
            if let Some(child) = child {
                print_tree(child, indent + 1, out);
            }
        }
        ParseResultKind::Choice { result, selected } => {
            let _ = writeln!(out, " [{selected}]");
            print_tree(result, indent + 1, out);
        }
        ParseResultKind::Identifier(text) => {
            let _ = writeln!(out, " {text:?}");
        }
        ParseResultKind::Keyword(text) | ParseResultKind::Operator(text) | ParseResultKind::Number(text) => {
            let _ = writeln!(out, " {text:?}");
        }
        ParseResultKind::String { text, string_type } => {
            let _ = writeln!(out, " {text:?} {string_type:?}");
        }
        ParseResultKind::EndOfInput => out.push('\n'),
    }
}

fn main() -> roastedduck_common::Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let tree = args.first().is_some_and(|arg| arg == "--tree");
    let legacy = args.first().is_some_and(|arg| arg == "--legacy");
    if tree || legacy {
        args.remove(0);
    }
    let sql = args.join(" ");
    if legacy {
        match roastedduck_parser::legacy::parse(&sql) {
            Ok(statements) => println!("{statements:#?}"),
            Err(error) => println!("ERROR {error}"),
        }
        return Ok(());
    }
    if tree {
        let grammar = CompiledGrammar::default_grammar()?;
        let tokens = roastedduck_parser::peg::tokenize_for_parser(&sql)?;
        let mut position = 0;
        while position < tokens.len() {
            let arena = ParseResultArena::default();
            let mut ctx = MatchContext::new(
                &tokens.tokens,
                MatchMode::BuildParseResult(&arena),
                roastedduck_parser::peg::matcher::IdentifierCaseMode::PreserveCase,
                true,
            );
            let (result, end) = execute(grammar, grammar.top_level_statement_matcher(), &mut ctx, position)?;
            let MatcherResult::Success(Some(result)) = result else {
                println!("no match; max token index {}", ctx.max_token_index);
                return Ok(());
            };
            let mut out = String::new();
            print_tree(result, 0, &mut out);
            println!("{out}");
            if end <= position {
                break;
            }
            position = end;
        }
        return Ok(());
    }
    match roastedduck_parser::parse_peg_bytes_with_options(sql.as_bytes(), &roastedduck_parser::ParserOptions::default()) {
        Ok(statements) => println!("{statements:#?}"),
        Err(error) => println!("ERROR {error}"),
    }
    Ok(())
}
