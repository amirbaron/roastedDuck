//! DuckDB's SQL parser: SQL text in, parse trees ([`roastedduck_ast::SqlStatement`]) out.
//!
//! [`parse`] is DuckDB 2.0.1's `Parser::ParseQuery`: the PEG parser of [`peg`]
//! (`src/parser/peg/`) tokenizes the query, matches one `TopLevelStatement` at a time with
//! the compiled grammar and transforms each match into DuckDB's parse tree — statements,
//! query nodes, table refs and parsed expressions. [`json::serialize_sql`] reproduces
//! `json_serialize_sql` on top of it.
//!
//! [`legacy`] is the 1.5 parser that DuckDB 2.0 ships as the `legacy_parser` extension
//! (`SET enable_legacy_parser = true`): [`roastedduck_pg_parser`] runs the
//! Postgres-derived grammar and the transformer of `transformer/` turns its node tree
//! into the parse tree, as `src/parser/transform/**` of DuckDB 1.5 does.
//!
//! # Layout
//!
//! `peg/` ports `src/parser/peg/` (tokenizer, grammar, matcher, transformer).
//! `transformer/` (the legacy transformer) has one module per area of DuckDB's
//! `transform/` directory:
//! `expression` (the dispatch and small expressions), `constant`, `star` (column refs
//! and `*`), `operator`, `function` (calls and windows), `subquery`, `typename`,
//! `select` (SELECT / set operations / VALUES / SHOW), `tableref`, `cte`, `pivot`,
//! `helpers` (ORDER BY, GROUP BY, samples, aliases), `ddl`, `dml` and `misc`; `build`
//! holds the parse-tree constructors with DuckDB's defaults. `equality` ports
//! `ParsedExpression::Equals` (used to deduplicate GROUP BY expressions), and
//! `candidates` the "Candidates: ..." hints of unrecognized enum values.
//!
//! Two files are generated: `transformer/node_tag.rs` (node tag numbers and names for
//! error messages) by `scripts/gen_node_tag.py <duckdb checkout>`, and the libc++
//! iteration orders `hash_order_fixture.txt` by `scripts/hash_order_fixture.cpp`.
//!
//! # Map ordering
//!
//! Some containers DuckDB serializes are `std::unordered_map`s (the named-parameter map,
//! the `EXCLUDE`/`REPLACE`/`RENAME` lists of `*`). Their order is part of the output, so
//! the transformer replays libc++'s hash-table algorithm (`hash_order`) and stores the
//! entries in DuckDB's iteration order.
//!
//! # Validation
//!
//! `examples/json_check` compares [`json::serialize_sql`] with the output of the C++
//! `json_serialize_sql` that `tools/corpus` records for every statement of the
//! sqllogictest corpus (`cargo run -p corpus -- extract`, then `-- oracle`), in all five
//! option variants it records:
//!
//! ```text
//! cargo run --release -p roastedduck-parser --example json_check -- \
//!     target/corpus/statements.jsonl target/corpus/serialized.jsonl
//! ```
//!
//! Besides whole queries, [`parse_expression_list`] and its siblings parse SQL
//! fragments, and [`highlight`] classifies the tokens of queries and error messages.
//!
//! `examples/parse_bench` and `scripts/parser_bench.cpp` time [`parse`] against
//! DuckDB's `Parser::ParseQuery` on a corpus file.

mod candidates;
pub mod equality;
pub mod hash_order;
pub mod highlight;
pub mod json;
mod lists;
pub mod peg;
mod transformer;

pub use transformer::build;
pub use transformer::expression::{negate_comparison, operator_to_expression_type};
pub use transformer::function::{
    is_excludable_window_function, is_orderable_window_function, window_to_expression_type,
};
pub use transformer::helpers::{get_value_f64, get_value_i64};
pub use transformer::star::{QualifiedColumnMap, serialized_exclude_list};

/// `ParsedExpression::IsScalar`, `HasSubquery` and child enumeration, for the PEG
/// transformer.
pub use equality::{children as expression_children, has_subquery, is_scalar};

use roastedduck_ast::{CreateInfo, SqlStatement, SqlStatementKind};
use roastedduck_common::{Error, Result};

pub use lists::{
    GroupBy, parse_column_definition, parse_column_definition_bytes, parse_column_list,
    parse_column_list_bytes, parse_expression_list, parse_group_by_list, parse_order_list, parse_update_list,
    parse_values_list,
};
pub use peg::keyword_helper::KeywordCategory;
pub use roastedduck_pg_parser::{SimplifiedToken, SimplifiedTokenType, strip_unicode_spaces};

/// `Parser::IsKeyword` (`DuckDBKeywordHelper::GetKeywordCategory`): the first category of
/// `text` as a keyword, if it is one.
pub fn keyword_category(text: &str) -> Option<KeywordCategory> {
    let grammar = peg::compiled_grammar::CompiledGrammar::default_grammar().ok()?;
    match grammar.keyword_helper.keyword_category(text) {
        KeywordCategory::None => None,
        category => Some(category),
    }
}

/// `Parser::KeywordList` (`DefaultKeywordMaps::ToList`): the reserved, unreserved,
/// type-function and column-name keywords with their category names, as
/// `duckdb_keywords()` lists them (a keyword of several categories is listed once per
/// category).
pub fn keyword_list() -> Vec<(String, &'static str)> {
    peg::compiled_grammar::CompiledGrammar::default_grammar()
        .map(|grammar| grammar.keyword_helper.keyword_list())
        .unwrap_or_default()
}

/// `Parser::Tokenize`: the tokens of `query` as the PEG tokenizer's highlight mode
/// (`HighlightTokenizerBehavior`) splits them, classified for highlighting; identifiers
/// that are words of the grammar count as keywords.
pub fn tokenize(query: &str) -> Vec<SimplifiedToken> {
    classified_tokens(query).map(|(token, _)| token).collect()
}

/// The tokens of a query, each with whether the query ends inside it (an open quote or
/// comment).
fn classified_tokens(query: &str) -> impl Iterator<Item = (SimplifiedToken, bool)> {
    use peg::tokenizer::TokenType;
    let grammar = peg::compiled_grammar::CompiledGrammar::default_grammar().ok();
    let tokens = grammar.and_then(|grammar| Some((grammar, peg::tokenize_for_highlight(query).ok()?)));
    tokens.into_iter().flat_map(|(grammar, tokens)| {
        tokens.into_iter().map(move |token| {
            let kind = match token.ty {
                TokenType::Keyword => SimplifiedTokenType::Keyword,
                TokenType::Identifier if grammar.keyword_helper.is_grammar_word(&token.text) => {
                    SimplifiedTokenType::Keyword
                }
                TokenType::StringLiteral => SimplifiedTokenType::StringConstant,
                TokenType::NumberLiteral => SimplifiedTokenType::NumericConstant,
                TokenType::Operator | TokenType::Terminator => SimplifiedTokenType::Operator,
                TokenType::Comment => SimplifiedTokenType::Comment,
                _ => SimplifiedTokenType::Identifier,
            };
            let start = token.offset;
            (SimplifiedToken { kind, start }, token.unterminated)
        })
    })
}

/// [`tokenize`] of query bytes; invalid UTF-8 is replaced before tokenizing.
pub fn tokenize_bytes(query: &[u8]) -> Vec<SimplifiedToken> {
    tokenize(&String::from_utf8_lossy(query))
}

/// The `error_subtype` DuckDB attaches to errors of the grammar (`ParserException::SyntaxError`).
pub const SYNTAX_ERROR: &str = "SYNTAX_ERROR";

/// Options of the parser (DuckDB's `ParserOptions`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools, reason = "the flags of DuckDB's ParserOptions")]
pub struct ParserOptions {
    /// Keep the case of unquoted identifiers (`preserve_identifier_case = 'preserve_case'`,
    /// the default); off is `lowercase`.
    pub preserve_identifier_case: bool,
    /// Uppercase unquoted identifiers (`preserve_identifier_case = 'uppercase'`).
    pub uppercase_identifiers: bool,
    /// Parse `/` as integer division (`integer_division`, default off).
    pub integer_division: bool,
    /// The nesting depth at which parsing fails (`max_expression_depth`, default 1000).
    pub max_expression_depth: u64,
    /// `~` and `!~` match the whole string (`regex_match_operator_semantics = 'full'`);
    /// by default they match a part of it.
    pub regex_full_match: bool,
    /// Enable the optional shell expression-statement grammar.
    pub shell_grammar: bool,
}

impl ParserOptions {
    /// `identifier_case_mode`: how unquoted identifiers are folded.
    pub const fn identifier_case_mode(&self) -> peg::matcher::IdentifierCaseMode {
        if self.uppercase_identifiers {
            peg::matcher::IdentifierCaseMode::Uppercase
        } else if self.preserve_identifier_case {
            peg::matcher::IdentifierCaseMode::PreserveCase
        } else {
            peg::matcher::IdentifierCaseMode::Lowercase
        }
    }
}

impl Default for ParserOptions {
    fn default() -> Self {
        Self {
            preserve_identifier_case: true,
            uppercase_identifiers: false,
            integer_division: false,
            max_expression_depth: 1000,
            regex_full_match: false,
            shell_grammar: false,
        }
    }
}

/// Parses `query` into statements with DuckDB's default options.
pub fn parse(query: &str) -> Result<Vec<SqlStatement>> {
    parse_with_options(query, &ParserOptions::default())
}

/// Parses `query` into statements (DuckDB's `Parser::ParseQuery`).
///
/// Each statement carries its own text (`query`), with `location` 0 and `length` the
/// text's length, like DuckDB's statements after parsing. Errors of the grammar are
/// parser errors tagged with [`SYNTAX_ERROR`] and positioned in the query; errors of the
/// transformer are whatever DuckDB raises there (parser, binder, not-implemented, ...).
pub fn parse_with_options(query: &str, options: &ParserOptions) -> Result<Vec<SqlStatement>> {
    parse_peg_bytes_with_options(query.as_bytes(), options)
}

/// Parses DuckDB SQL bytes, preserving native names and statement source bytes.
pub fn parse_bytes(query: &[u8]) -> Result<Vec<SqlStatement>> {
    parse_bytes_with_options(query, &ParserOptions::default())
}

/// Native SQL ingress with the same syntax and transformer options as the text API.
pub fn parse_bytes_with_options(query: &[u8], options: &ParserOptions) -> Result<Vec<SqlStatement>> {
    parse_peg_bytes_with_options(query, options)
}

/// `Parser::NormalizeSQLString`: rejects invalid UTF-8 (`Invalid UTF-8 in query (...)`)
/// and replaces Unicode spaces outside quotes and comments with spaces of the same width.
pub fn normalize_sql_string(query: &[u8]) -> Result<std::borrow::Cow<'_, str>> {
    let text = std::str::from_utf8(query).map_err(|error| {
        // `Utf8Proc::Analyze`'s reason and position
        let (reason, position) = match roastedduck_common::utf8::analyze_with_position(query) {
            Err((roastedduck_common::utf8::UnicodeInvalidReason::InvalidUnicode, position)) => {
                ("invalid unicode", position)
            }
            Err((_, position)) => ("byte sequence mismatch", position),
            Ok(_) => ("byte sequence mismatch", error.valid_up_to()),
        };
        peg::syntax_error(format!("Invalid UTF-8 in query ({reason})"), position, None)
    })?;
    if text.is_ascii() {
        return Ok(std::borrow::Cow::Borrowed(text));
    }
    Ok(match roastedduck_pg_parser::replace_unicode_spaces_keep_offsets(text) {
        Some(stripped) => std::borrow::Cow::Owned(stripped),
        None => std::borrow::Cow::Borrowed(text),
    })
}

/// `Parser::ParseQuery` with the built-in PEG parser.
pub fn parse_peg_bytes_with_options(query: &[u8], options: &ParserOptions) -> Result<Vec<SqlStatement>> {
    let query = normalize_sql_string(query)?;
    peg::parse_query(&query, options)
}

/// The 1.5.6 parser (DuckDB's `legacy_parser` extension): the Postgres grammar of
/// `roastedduck_pg_parser` and the transformer of `transformer/`.
pub mod legacy {
    use super::{ParserOptions, Result, SqlStatement, SqlStatementKind, syntax_error, transformer};

    /// Parses `query` into statements with DuckDB's default options.
    pub fn parse(query: &str) -> Result<Vec<SqlStatement>> {
        parse_with_options(query, &ParserOptions::default())
    }

    /// Parses `query` into statements (DuckDB's `Parser::ParseQuery`).
    ///
    /// Each statement carries its own text (`query`), with `location` 0 and `length` the
    /// text's length, like DuckDB's statements after parsing. Errors of the grammar are
    /// parser errors tagged with [`SYNTAX_ERROR`] and positioned in the query; errors of the
    /// transformer are whatever DuckDB raises there (parser, binder, not-implemented, ...).
    pub fn parse_with_options(query: &str, options: &ParserOptions) -> Result<Vec<SqlStatement>> {
        parse_bytes_with_options(query.as_bytes(), options)
    }

    /// Parses DuckDB SQL bytes, preserving native names and statement source bytes.
    pub fn parse_bytes(query: &[u8]) -> Result<Vec<SqlStatement>> {
        parse_bytes_with_options(query, &ParserOptions::default())
    }

    /// Native SQL ingress with the same syntax and transformer options as the text API
    /// (the extension's `LegacyParse`: a statement's text runs from its start to the start
    /// of the next statement, the last one to the end of the query).
    pub fn parse_bytes_with_options(query: &[u8], options: &ParserOptions) -> Result<Vec<SqlStatement>> {
        if let Some(stripped) = roastedduck_pg_parser::strip_unicode_spaces_bytes(query) {
            return parse_bytes_with_options(&stripped, options);
        }
        let pg_options = roastedduck_pg_parser::ParserOptions {
            preserve_identifier_case: options.preserve_identifier_case,
        };
        let raw = roastedduck_pg_parser::parse_bytes_with_options(query, &pg_options)
            .map_err(|error| syntax_error(&error))?;
        if raw.is_empty() {
            return Ok(Vec::new());
        }
        let mut statements = transformer::Transformer::new(*options, query).transform_parse_tree(&raw)?;
        for index in 1..statements.len() {
            let next_start = statements[index].location;
            let statement = &mut statements[index - 1];
            statement.length = next_start.saturating_sub(statement.location);
        }
        if let Some(last) = statements.last_mut() {
            last.length = (query.len() as u64).saturating_sub(last.location);
        }
        for statement in &mut statements {
            let start = usize::try_from(statement.location)
                .unwrap_or(usize::MAX)
                .min(query.len());
            let end = start
                .saturating_add(usize::try_from(statement.length).unwrap_or(usize::MAX))
                .min(query.len());
            statement.query = query[start..end].into();
            statement.location = 0;
            statement.length = statement.query.len() as u64;
            if let SqlStatementKind::Create(info) = &mut statement.kind {
                super::set_create_sql(info, &statement.query);
            }
        }
        Ok(statements)
    }
}

/// `SplitQueries`: the statements of `query` at its `;` tokens, trimmed and each ending in
/// its `;` (the last one as it is).
pub fn split_queries(query: &str) -> Vec<roastedduck_common::ByteString> {
    split_queries_bytes(query.as_bytes())
}

/// Native byte statement splitting at scanner semicolon tokens.
pub fn split_queries_bytes(query: &[u8]) -> Vec<roastedduck_common::ByteString> {
    let trim = |mut segment: &[u8]| {
        let space = |byte: u8| matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r');
        while segment.first().is_some_and(|byte| space(*byte)) {
            segment = &segment[1..];
        }
        while segment.last().is_some_and(|byte| space(*byte)) {
            segment = &segment[..segment.len() - 1];
        }
        roastedduck_common::ByteString::from(segment)
    };
    let mut queries = Vec::new();
    let mut last_split = 0;
    for token in roastedduck_pg_parser::tokenize_bytes(query) {
        if token.kind == SimplifiedTokenType::Operator && query.get(token.start) == Some(&b';') {
            let mut segment = trim(&query[last_split..token.start]);
            if !segment.is_empty() {
                segment.push(b';');
                queries.push(segment);
            }
            last_split = token.start + 1;
        }
    }
    let segment = trim(&query[last_split..]);
    if !segment.is_empty() {
        queries.push(segment);
    }
    queries
}

fn set_create_sql(info: &mut CreateInfo, sql: &[u8]) {
    info.sql = sql.into();
}

/// `ParserException::SyntaxError`: grammar errors keep their message and position and
/// are tagged as syntax errors (the subtype set before the position).
fn syntax_error(error: &Error) -> Error {
    let position = error.position();
    Error::new_bytes(error.kind(), error.raw_message_bytes().to_vec())
        .with_subtype(SYNTAX_ERROR)
        .with_position(position)
}

#[cfg(test)]
mod tests;
