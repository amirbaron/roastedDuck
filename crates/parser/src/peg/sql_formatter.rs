//! The SQL pretty-printer behind `duckdb_format_sql` (DuckDB's
//! `src/parser/peg/sql_formatter.cpp`, `sql_formatter.hpp`).
//!
//! The formatter works on the highlight tokenizer's tokens and then on lines of text: the
//! token stream becomes a multiline string with clause keywords on their own lines
//! (phase 1), and later passes inline short struct literals and clauses, lift the first
//! WHERE/HAVING predicate, put CREATE TABLE columns one per line and break long CASE
//! expressions and parenthesized lists. Positions are bytes, as in the C++ code; the
//! text passes cut only at ASCII characters and token boundaries.

use roastedduck_common::utf8::native_grapheme_cluster;

use super::tokenizer::{MatcherToken, TokenType};

/// How SQL keywords are cased in the output (`KeywordCase`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeywordCase {
    /// Uppercase structural keywords; keep the case of unreserved keywords used as
    /// identifiers (`name`, `value`). The default.
    #[default]
    Upper,
    /// Lowercase every keyword.
    Lower,
    /// Keep the original case of every keyword token.
    Preserve,
}

/// Configuration of the pretty-printer (`FormatterConfig`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatterConfig {
    /// Spaces per indentation level.
    pub indent_size: usize,
    /// The widest a clause keyword with its content may be to stay on one line; 0
    /// always emits multiline output.
    pub inline_threshold: usize,
    pub keyword_case: KeywordCase,
}

impl Default for FormatterConfig {
    fn default() -> Self {
        Self {
            indent_size: 4,
            inline_threshold: 100,
            keyword_case: KeywordCase::Upper,
        }
    }
}

/// `FormatSQL`: pretty-prints `sql`.
pub fn format_sql(sql: &str, config: &FormatterConfig) -> String {
    SqlFormatter { config }.format(sql)
}

/// `Utf8Proc::RenderWidth(const string &)`: the width of the first code point of every
/// grapheme cluster.
fn render_width(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut width = 0;
    let mut position = 0;
    while position < bytes.len() {
        match native_grapheme_cluster(bytes, position) {
            Ok((next, cluster_width)) => {
                width += cluster_width;
                position = next.max(position + 1);
            }
            Err(_) => position += 1,
        }
    }
    width
}

fn upper(text: &str) -> String {
    text.to_ascii_uppercase()
}

fn spaces(count: usize) -> String {
    " ".repeat(count)
}

/// `SQLFormatter::IsClauseKeyword`: structural keywords that start a new line.
fn is_clause_keyword(kw: &str) -> bool {
    const CLAUSE_KEYWORDS: &[&str] = &[
        "SELECT", "FROM", "WHERE", "HAVING", "LIMIT", "OFFSET", "JOIN", "UNION", "INTERSECT", "EXCEPT", "WITH",
        "INSERT", "UPDATE", "DELETE", "SET", "RETURNING", "VALUES", "CREATE", "DROP", "ALTER", "TRUNCATE", "QUALIFY",
        "PIVOT", "UNPIVOT", "REFRESH", "INSTALL", "LOAD", "ATTACH", "DETACH", "CHECKPOINT", "FORCE", "COPY",
    ];
    CLAUSE_KEYWORDS.contains(&kw)
}

/// `SQLFormatter::IsJoinModifier`.
fn is_join_modifier(kw: &str) -> bool {
    matches!(kw, "INNER" | "LEFT" | "RIGHT" | "FULL" | "CROSS" | "NATURAL")
}

/// `SQLFormatter::IsClauseKeywordLine`: every clause keyword as it appears on a line of
/// the output, single words and compound forms.
fn is_clause_keyword_line(trimmed: &str) -> bool {
    const ALL_CLAUSE_STRINGS: &[&str] = &[
        // single-word clause starters
        "SELECT",
        "FROM",
        "WHERE",
        "HAVING",
        "LIMIT",
        "OFFSET",
        "JOIN",
        "UNION",
        "INTERSECT",
        "EXCEPT",
        "WITH",
        "INSERT",
        "UPDATE",
        "DELETE",
        "SET",
        "RETURNING",
        "VALUES",
        "CREATE",
        "DROP",
        "ALTER",
        "TRUNCATE",
        "QUALIFY",
        "PIVOT",
        "UNPIVOT",
        "REFRESH",
        "INSTALL",
        "LOAD",
        "ATTACH",
        "DETACH",
        "CHECKPOINT",
        "COPY",
        "FORCE",
        // compound clause keywords
        "GROUP BY",
        "ORDER BY",
        "PARTITION BY",
        "UNION ALL",
        "UNION DISTINCT",
        "INTERSECT ALL",
        "INTERSECT DISTINCT",
        "EXCEPT ALL",
        "EXCEPT DISTINCT",
        "INNER JOIN",
        "CROSS JOIN",
        "NATURAL JOIN",
        "LEFT JOIN",
        "LEFT OUTER JOIN",
        "RIGHT JOIN",
        "RIGHT OUTER JOIN",
        "FULL JOIN",
        "FULL OUTER JOIN",
        "INSERT INTO",
        "DELETE FROM",
        "ON CONFLICT",
        "WITH RECURSIVE",
        "FORCE CHECKPOINT",
        // DDL compound keywords
        "CREATE TABLE",
        "CREATE VIEW",
        "CREATE INDEX",
        "CREATE UNIQUE INDEX",
        "CREATE SCHEMA",
        "CREATE SEQUENCE",
        "CREATE MACRO",
        "CREATE FUNCTION",
        "CREATE TYPE",
        "CREATE TEMP TABLE",
        "CREATE TEMP VIEW",
        "CREATE TEMPORARY TABLE",
        "CREATE TEMPORARY VIEW",
        "CREATE OR REPLACE TABLE",
        "CREATE OR REPLACE VIEW",
        "CREATE OR REPLACE INDEX",
        "CREATE OR REPLACE MACRO",
        "CREATE OR REPLACE FUNCTION",
        "CREATE OR REPLACE TYPE",
        "CREATE OR REPLACE TEMP TABLE",
        "CREATE OR REPLACE TEMP VIEW",
        "CREATE OR REPLACE TEMPORARY TABLE",
        "CREATE OR REPLACE TEMPORARY VIEW",
        "ALTER TABLE",
    ];
    ALL_CLAUSE_STRINGS.contains(&upper(trimmed).as_str())
}

/// `SQLFormatter::ShouldUppercase`: structural keywords that are always uppercased;
/// unreserved keywords used as identifiers keep their case.
fn should_uppercase(kw: &str) -> bool {
    const UPPERCASE_SET: &[&str] = &[
        "SELECT",
        "DISTINCT",
        "FROM",
        "WHERE",
        "HAVING",
        "LIMIT",
        "OFFSET",
        "GROUP",
        "BY",
        "ORDER",
        "UNION",
        "INTERSECT",
        "EXCEPT",
        "ALL",
        "JOIN",
        "INNER",
        "LEFT",
        "RIGHT",
        "FULL",
        "OUTER",
        "CROSS",
        "NATURAL",
        "ON",
        "USING",
        "WITH",
        "RECURSIVE",
        "INSERT",
        "INTO",
        "UPDATE",
        "DELETE",
        "MERGE",
        "MATCHED",
        "SET",
        "VALUES",
        "RETURNING",
        "OVERRIDING",
        "CREATE",
        "DROP",
        "ALTER",
        "TRUNCATE",
        "TABLE",
        "VIEW",
        "INDEX",
        "SCHEMA",
        "DATABASE",
        "SEQUENCE",
        "MATERIALIZED",
        "TEMP",
        "TEMPORARY",
        "IF",
        "NOT",
        "EXISTS",
        "OR",
        "REPLACE",
        "UNIQUE",
        "PRIMARY",
        "KEY",
        "FOREIGN",
        "REFERENCES",
        "DEFAULT",
        "CONSTRAINT",
        "CHECK",
        "GENERATED",
        "ALWAYS",
        "IDENTITY",
        "STORED",
        "VIRTUAL",
        "COLUMN",
        "ADD",
        "RENAME",
        "COPY",
        "AND",
        "IS",
        "NULL",
        "TRUE",
        "FALSE",
        "IN",
        "LIKE",
        "ILIKE",
        "GLOB",
        "BETWEEN",
        "SIMILAR",
        "SOME",
        "ANY",
        "OVERLAPS",
        "CASE",
        "WHEN",
        "THEN",
        "ELSE",
        "END",
        "AS",
        "ASC",
        "DESC",
        "NULLS",
        "FIRST",
        "LAST",
        "OVER",
        "PARTITION",
        "ROWS",
        "RANGE",
        "GROUPS",
        "UNBOUNDED",
        "PRECEDING",
        "FOLLOWING",
        "CURRENT",
        "ROW",
        "EXCLUDE",
        "TIES",
        "OTHERS",
        "CAST",
        "TRY_CAST",
        "QUALIFY",
        "PIVOT",
        "UNPIVOT",
        "BEGIN",
        "COMMIT",
        "ROLLBACK",
        "TRANSACTION",
        "SAVEPOINT",
        "RELEASE",
        "EXPLAIN",
        "ANALYZE",
        "DESCRIBE",
        "SHOW",
        "PRAGMA",
        "ATTACH",
        "DETACH",
        "CHECKPOINT",
        "VACUUM",
        "LOAD",
        "INSTALL",
        "FORCE",
        "POSITIONAL",
        "ASOF",
        "LATERAL",
        "TABLESAMPLE",
        "REPEATABLE",
        "SYSTEM",
        "BERNOULLI",
        "RESERVOIR",
        "NEAREST",
        "APPROX",
        "EXACT",
        "DISTANCE",
        "SIMILARITY",
    ];
    UPPERCASE_SET.contains(&kw)
}

/// Keywords after which `(` follows without a space: function-like keywords and type
/// names (`FormatMultiline`'s `no_space_before_paren`).
const NO_SPACE_BEFORE_PAREN: &[&str] = &[
    "COALESCE",
    "NULLIF",
    "CAST",
    "TRY_CAST",
    "EXTRACT",
    "OVERLAY",
    "POSITION",
    "SUBSTRING",
    "TRIM",
    "GROUPING",
    "GROUPING_ID",
    "TREAT",
    "XMLATTRIBUTES",
    "XMLCONCAT",
    "XMLELEMENT",
    "XMLFOREST",
    "XMLNAMESPACES",
    "XMLPARSE",
    "XMLPI",
    "XMLROOT",
    "XMLSERIALIZE",
    "XMLTABLE",
    "XMLEXISTS",
    "BIGINT",
    "BIT",
    "BOOLEAN",
    "CHAR",
    "CHARACTER",
    "DEC",
    "DECIMAL",
    "FLOAT",
    "INT",
    "INTEGER",
    "INTERVAL",
    "MAP",
    "NATIONAL",
    "NCHAR",
    "NUMERIC",
    "PRECISION",
    "REAL",
    "SMALLINT",
    "STRUCT",
    "TIME",
    "TIMESTAMP",
    "VARCHAR",
];

/// `DetectCompoundClause`'s fixed multi-word clause keywords.
const FIXED_COMPOUNDS: &[&[&str]] = &[
    // two-word clauses
    &["GROUP", "BY"],
    &["ORDER", "BY"],
    &["PARTITION", "BY"],
    &["ALTER", "TABLE"],
    &["INSERT", "INTO"],
    &["DELETE", "FROM"],
    &["ON", "CONFLICT"],
    &["FORCE", "CHECKPOINT"],
    // set operations with a qualifier
    &["UNION", "ALL"],
    &["UNION", "DISTINCT"],
    &["INTERSECT", "ALL"],
    &["INTERSECT", "DISTINCT"],
    &["EXCEPT", "ALL"],
    &["EXCEPT", "DISTINCT"],
    // JOIN variants
    &["INNER", "JOIN"],
    &["CROSS", "JOIN"],
    &["NATURAL", "JOIN"],
    &["LEFT", "JOIN"],
    &["LEFT", "OUTER", "JOIN"],
    &["RIGHT", "JOIN"],
    &["RIGHT", "OUTER", "JOIN"],
    &["FULL", "JOIN"],
    &["FULL", "OUTER", "JOIN"],
    // WITH RECURSIVE
    &["WITH", "RECURSIVE"],
    // special CREATE form
    &["CREATE", "UNIQUE", "INDEX"],
];

/// `CREATE [OR REPLACE] [TEMP | TEMPORARY] <object>`: the prefixes and objects
/// `DetectCompoundClause` multiplies out.
const CREATE_PREFIXES: &[&[&str]] = &[
    &["CREATE"],
    &["CREATE", "TEMP"],
    &["CREATE", "TEMPORARY"],
    &["CREATE", "OR", "REPLACE"],
    &["CREATE", "OR", "REPLACE", "TEMP"],
    &["CREATE", "OR", "REPLACE", "TEMPORARY"],
];
const CREATE_OBJECTS: &[&str] = &["TABLE", "VIEW", "INDEX", "SCHEMA", "SEQUENCE", "MACRO", "FUNCTION", "TYPE"];

/// `kCompoundKeywords`: the fixed compounds, then every CREATE prefix with every object.
fn compound_keywords() -> &'static [Vec<&'static str>] {
    static COMPOUNDS: std::sync::OnceLock<Vec<Vec<&'static str>>> = std::sync::OnceLock::new();
    COMPOUNDS.get_or_init(|| {
        let mut result: Vec<Vec<&'static str>> = FIXED_COMPOUNDS.iter().map(|entry| entry.to_vec()).collect();
        for prefix in CREATE_PREFIXES {
            for object in CREATE_OBJECTS {
                let mut entry = prefix.to_vec();
                entry.push(object);
                result.push(entry);
            }
        }
        result
    })
}

/// `SQLFormatter::Tokenize`: the highlight tokenizer's tokens, without the end sentinel.
fn tokenize(sql: &str) -> Vec<MatcherToken> {
    // the highlight behavior never fails
    super::tokenize_for_highlight(sql).unwrap_or_default()
}

/// `SQLFormatter::IsParameterStart`: `$` followed by a name or a number.
fn is_parameter_start(tokens: &[MatcherToken], token_idx: usize) -> bool {
    tokens[token_idx].ty == TokenType::Operator
        && tokens[token_idx].text == "$"
        && token_idx + 1 < tokens.len()
        && matches!(
            tokens[token_idx + 1].ty,
            TokenType::Identifier | TokenType::Keyword | TokenType::NumberLiteral
        )
}

/// `SQLFormatter::SkipNonCodeToken`: when `pos` is inside a string literal, a comment, a
/// quoted identifier or a parameter, moves `pos` to its last byte and returns true, so
/// the text passes treat them as opaque.
fn skip_non_code_token(tokens: &[MatcherToken], token_idx: &mut usize, pos: &mut usize) -> bool {
    while *token_idx < tokens.len() && tokens[*token_idx].offset + tokens[*token_idx].length <= *pos {
        *token_idx += 1;
    }
    if *token_idx == tokens.len() {
        return false;
    }
    let token = &tokens[*token_idx];
    if token.offset > *pos {
        return false;
    }
    // keep parameters opaque in the later text-based passes
    if is_parameter_start(tokens, *token_idx) {
        *token_idx += 1;
        let name = &tokens[*token_idx];
        *pos = name.offset + name.length - 1;
        return true;
    }
    let quoted_identifier =
        token.ty == TokenType::Identifier && (token.text.starts_with('"') || token.text.starts_with('`'));
    if token.ty != TokenType::StringLiteral && token.ty != TokenType::Comment && !quoted_identifier {
        return false;
    }
    let mut length = token.length;
    // keep the newline ending a line comment as a formatting boundary
    if token.ty == TokenType::Comment && token.text.starts_with("--") {
        let text = token.text.as_bytes();
        while length > 0 && (text[length - 1] == b'\n' || text[length - 1] == b'\r') {
            length -= 1;
        }
    }
    if token.offset + length <= *pos {
        return false;
    }
    *pos = token.offset + length - 1;
    true
}

/// `SQLFormatter::PeekKeyword`: the uppercased keyword `offset` tokens after `i`, or "".
fn peek_keyword(tokens: &[MatcherToken], i: usize, offset: usize) -> String {
    match tokens.get(i + offset) {
        Some(token) if token.ty == TokenType::Keyword => upper(&token.text),
        _ => String::new(),
    }
}

/// `SQLFormatter::DetectCompoundClause`: the clause keyword starting at `tokens[i]` as
/// (additional tokens it spans, uppercased text, original text joined by spaces), or
/// `None` when the token starts no clause.
fn detect_compound_clause(tokens: &[MatcherToken], i: usize) -> Option<(usize, String, String)> {
    let kw = upper(&tokens[i].text);
    // the longest compound whose first word is kw
    let mut best: Option<&Vec<&'static str>> = None;
    for entry in compound_keywords() {
        if kw != entry[0] {
            continue;
        }
        let matched = (1..entry.len()).all(|k| peek_keyword(tokens, i, k) == entry[k]);
        if matched && best.is_none_or(|best| entry.len() > best.len()) {
            best = Some(entry);
        }
    }
    if let Some(best) = best {
        let extra = best.len() - 1;
        let mut compound_text = kw;
        let mut original_text = tokens[i].text.clone();
        for k in 1..=extra {
            compound_text.push(' ');
            compound_text.push_str(best[k]);
            original_text.push(' ');
            original_text.push_str(&tokens[i + k].text);
        }
        return Some((extra, compound_text, original_text));
    }
    // a single-word clause keyword or join modifier
    if is_clause_keyword(&kw) || is_join_modifier(&kw) {
        return Some((0, kw, tokens[i].text.clone()));
    }
    None
}

/// `SQLFormatter::LeadingSpaces`.
fn leading_spaces(line: &str) -> usize {
    line.bytes().take_while(|&byte| byte == b' ').count()
}

/// `SQLFormatter::TrimLeft`.
fn trim_left(line: &str) -> &str {
    &line[leading_spaces(line)..]
}

/// `SQLFormatter::SplitLines`: splits at newlines outside literals and comments.
fn split_lines(formatted: &str) -> Vec<String> {
    let tokens = tokenize(formatted);
    let bytes = formatted.as_bytes();
    let mut token_idx = 0;
    let mut lines = Vec::new();
    let mut start = 0;
    let mut k = 0;
    while k <= bytes.len() {
        if !skip_non_code_token(&tokens, &mut token_idx, &mut k) && (k == bytes.len() || bytes[k] == b'\n') {
            lines.push(formatted[start..k].to_string());
            start = k + 1;
        }
        k += 1;
    }
    lines
}

/// `SQLFormatter::JoinLines`.
fn join_lines(lines: &[String]) -> String {
    lines.join("\n")
}

/// The per-paren state of phase 1 (`ParenInfo`).
struct ParenInfo {
    has_clauses: bool,
    /// The indent of the closing `)`.
    close_indent: i64,
    /// The indent of clause keywords inside this paren.
    inner_clause_indent: i64,
}

/// The output and state of phase 1 (`FormatMultiline`'s locals and lambdas).
#[allow(
    clippy::struct_excessive_bools,
    reason = "the flags of DuckDB's FormatMultiline, kept one to one"
)]
struct Multiline {
    result: String,
    at_line_start: bool,
    after_clause: bool,
    prev_was_keyword: bool,
    /// After BETWEEN, cleared by the next AND.
    in_between: bool,
    /// The uppercased text of the latest clause keyword.
    last_clause: String,
    /// The uppercased text of the latest keyword token, deciding whether `(` gets a
    /// space before it.
    prev_keyword: String,
    paren_stack: Vec<ParenInfo>,
    indent_size: i64,
}

impl Multiline {
    fn last_byte(&self) -> Option<u8> {
        self.result.as_bytes().last().copied()
    }

    fn write_indent(&mut self, n: i64) {
        for _ in 0..n.max(0) {
            self.result.push(' ');
        }
        self.at_line_start = false;
    }

    fn write_newline(&mut self) {
        self.result.push('\n');
        self.at_line_start = true;
    }

    fn write_space(&mut self) {
        if !self.at_line_start && !matches!(self.last_byte(), None | Some(b' ' | b'(' | b'.' | b'[' | b':')) {
            self.result.push(' ');
        }
    }

    fn clause_indent(&self) -> i64 {
        self.paren_stack.last().map_or(0, |paren| paren.inner_clause_indent)
    }

    fn content_indent(&self) -> i64 {
        self.clause_indent() + self.indent_size
    }

    fn pop_trailing_space(&mut self) {
        if self.last_byte() == Some(b' ') {
            self.result.pop();
        }
    }

    fn emit_clause(&mut self, kw_text: &str, upper_compound: String, upper_last_word: String) {
        if !self.result.is_empty() && !self.at_line_start {
            self.write_newline();
            self.write_indent(self.clause_indent());
        } else if self.at_line_start && self.clause_indent() > 0 {
            self.write_indent(self.clause_indent());
        }
        self.result.push_str(kw_text);
        self.at_line_start = false;
        self.after_clause = true;
        self.prev_was_keyword = true;
        self.prev_keyword = upper_last_word;
        self.last_clause = upper_compound;
        if let Some(paren) = self.paren_stack.last_mut() {
            paren.has_clauses = true;
        }
    }

    /// The start of a token after a clause keyword goes on the next line at the content
    /// indent; otherwise it is separated by a space.
    fn start_content(&mut self) {
        if self.after_clause {
            self.write_newline();
            self.write_indent(self.content_indent());
            self.after_clause = false;
        } else if !self.result.is_empty() && self.last_byte() != Some(b'.') {
            self.write_space();
        }
    }
}

/// `SQLFormatter`.
struct SqlFormatter<'c> {
    config: &'c FormatterConfig,
}

impl SqlFormatter<'_> {
    /// `SQLFormatter::Format`: the phases in order.
    fn format(&self, sql: &str) -> String {
        let tokens = tokenize(sql);
        if tokens.is_empty() {
            return sql.to_string();
        }
        let multiline = self.format_multiline(sql, &tokens);
        let struct_inlined = self.inline_struct_literals(&multiline);
        let merged = self.merge_short_clauses(&struct_inlined);
        let collapsed = self.collapse_first_condition(&merged);
        let expanded = self.expand_table_definition(&collapsed);
        let case_expanded = self.expand_case_expressions(&expanded);
        let mut result = self.expand_long_paren_lists(&case_expanded);
        // strip trailing whitespace and newlines
        while matches!(result.as_bytes().last(), Some(b'\n' | b'\r' | b' ')) {
            result.pop();
        }
        result
    }

    /// `SQLFormatter::ApplyCase`: `is_structural` keywords (clause and set-operator
    /// keywords) are uppercased in UPPER mode regardless of `ShouldUppercase`.
    fn apply_case(&self, upper_kw: &str, orig_kw: &str, is_structural: bool) -> String {
        match self.config.keyword_case {
            KeywordCase::Upper => {
                if is_structural || should_uppercase(upper_kw) {
                    upper_kw.to_string()
                } else {
                    orig_kw.to_string()
                }
            }
            KeywordCase::Lower => upper_kw.to_ascii_lowercase(),
            KeywordCase::Preserve => orig_kw.to_string(),
        }
    }

    /// Phase 1 (`FormatMultiline`): the token stream as a multiline string.
    fn format_multiline(&self, sql: &str, tokens: &[MatcherToken]) -> String {
        let mut out = Multiline {
            result: String::with_capacity(tokens.len() * 8),
            at_line_start: true,
            after_clause: false,
            prev_was_keyword: false,
            in_between: false,
            last_clause: String::new(),
            prev_keyword: String::new(),
            paren_stack: Vec::new(),
            indent_size: self.config.indent_size as i64,
        };
        let sql_bytes = sql.as_bytes();
        let mut i = 0;
        while i < tokens.len() {
            let tok = &tokens[i];
            let is_operator = |text: &str| tok.ty == TokenType::Operator && tok.text == text;

            if tok.ty == TokenType::Terminator {
                out.after_clause = false;
                out.prev_was_keyword = false;
                out.in_between = false;
                out.last_clause.clear();
                out.result.push(';');
                out.at_line_start = false;
                // the next statement starts on a new line; a blank line between
                // statements is kept
                if i + 1 < tokens.len() {
                    out.write_newline();
                    let end_of_semi = tok.offset + tok.length;
                    let next_start = tokens[i + 1].offset;
                    let newline_count = (end_of_semi..next_start.min(sql_bytes.len()))
                        .filter(|&k| sql_bytes[k] == b'\n')
                        .count();
                    if newline_count >= 2 {
                        out.write_newline();
                    }
                }
                i += 1;
                continue;
            }

            if tok.ty == TokenType::Comment {
                // the formatter manages newlines itself
                let comment_text = tok.text.trim_end_matches(['\n', '\r']);
                let is_block = comment_text.starts_with("/*");
                let is_line = comment_text.starts_with("--");
                if is_block && out.result.is_empty() {
                    // block comments before the first statement go at column 0
                } else if is_block && out.at_line_start {
                    out.write_indent(out.clause_indent());
                } else {
                    out.write_space();
                }
                out.result.push_str(comment_text);
                if is_line || is_block {
                    out.write_newline();
                }
                out.after_clause = false;
                out.prev_was_keyword = false;
                i += 1;
                continue;
            }

            if is_operator("(") {
                // a space before '(' after most keywords (AS, IN, EXISTS, OVER, ...), but
                // not after function-like keywords and type names
                if out.prev_was_keyword
                    && !NO_SPACE_BEFORE_PAREN.contains(&out.prev_keyword.as_str())
                    && !out.at_line_start
                {
                    out.write_space();
                }
                out.after_clause = false;
                out.prev_was_keyword = false;
                out.result.push('(');
                out.at_line_start = false;
                let ci = out.content_indent();
                out.paren_stack.push(ParenInfo {
                    has_clauses: false,
                    close_indent: ci,
                    inner_clause_indent: ci + out.indent_size,
                });
                i += 1;
                continue;
            }

            if is_operator(")") {
                out.after_clause = false;
                out.prev_was_keyword = false;
                let had_clauses = out.paren_stack.last().is_some_and(|paren| paren.has_clauses);
                let close_indent = out.paren_stack.last().map_or(0, |paren| paren.close_indent);
                out.paren_stack.pop();
                if had_clauses && !out.at_line_start {
                    out.write_newline();
                    out.write_indent(close_indent);
                }
                out.result.push(')');
                out.at_line_start = false;
                i += 1;
                continue;
            }

            // a struct literal is always multiline here; phase 2 inlines short ones
            if is_operator("{") {
                out.prev_was_keyword = false;
                if out.after_clause {
                    out.write_newline();
                    out.write_indent(out.content_indent());
                    out.after_clause = false;
                } else {
                    out.write_space();
                }
                out.result.push('{');
                out.at_line_start = false;
                let ci = out.content_indent();
                out.paren_stack.push(ParenInfo {
                    has_clauses: true,
                    close_indent: ci,
                    inner_clause_indent: ci + out.indent_size,
                });
                out.after_clause = true;
                i += 1;
                continue;
            }

            if is_operator("}") {
                out.after_clause = false;
                out.prev_was_keyword = false;
                let close_indent = out.paren_stack.last().map_or(0, |paren| paren.close_indent);
                out.paren_stack.pop();
                if !out.at_line_start {
                    out.write_newline();
                    out.write_indent(close_indent);
                }
                out.result.push('}');
                out.at_line_start = false;
                i += 1;
                continue;
            }

            if is_operator("[") {
                out.after_clause = false;
                out.prev_was_keyword = false;
                if !out.at_line_start && !matches!(out.last_byte(), None | Some(b' ' | b'(' | b'[' | b'.')) {
                    out.result.push(' ');
                }
                out.result.push('[');
                out.at_line_start = false;
                // brackets are array literals: a paren level keeps their commas inline
                let ci = out.content_indent();
                out.paren_stack.push(ParenInfo {
                    has_clauses: false,
                    close_indent: ci,
                    inner_clause_indent: ci + out.indent_size,
                });
                i += 1;
                continue;
            }

            if is_operator("]") {
                out.after_clause = false;
                out.prev_was_keyword = false;
                out.paren_stack.pop();
                out.pop_trailing_space();
                out.result.push(']');
                out.at_line_start = false;
                i += 1;
                continue;
            }

            if is_operator(",") {
                out.after_clause = false;
                out.prev_was_keyword = false;
                out.result.push(',');
                out.at_line_start = false;
                if out.paren_stack.last().is_none_or(|paren| paren.has_clauses) {
                    out.write_newline();
                    out.write_indent(out.content_indent());
                } else {
                    out.result.push(' ');
                }
                i += 1;
                continue;
            }

            if tok.text == "." && matches!(tok.ty, TokenType::Operator | TokenType::NumberLiteral) {
                out.after_clause = false;
                out.prev_was_keyword = false;
                out.pop_trailing_space();
                out.result.push('.');
                out.at_line_start = false;
                i += 1;
                continue;
            }

            // ':' (struct key-value separator): no space before, a space after
            if is_operator(":") {
                out.after_clause = false;
                out.prev_was_keyword = false;
                out.pop_trailing_space();
                out.result.push_str(": ");
                out.at_line_start = false;
                i += 1;
                continue;
            }

            // '::' binds tightly
            if is_operator("::") {
                out.after_clause = false;
                out.prev_was_keyword = false;
                out.pop_trailing_space();
                out.result.push_str("::");
                out.at_line_start = false;
                i += 1;
                continue;
            }

            // a parameter is one unit: a keyword used as its name neither starts a clause
            // nor changes case
            if is_parameter_start(tokens, i) {
                if out.after_clause {
                    out.write_newline();
                    out.write_indent(out.content_indent());
                    out.after_clause = false;
                } else {
                    out.write_space();
                }
                out.result.push('$');
                out.result.push_str(&tokens[i + 1].text);
                out.at_line_start = false;
                out.prev_was_keyword = false;
                out.prev_keyword.clear();
                i += 2;
                continue;
            }

            if tok.ty == TokenType::Keyword {
                if let Some((extra, compound_text, original_text)) = detect_compound_clause(tokens, i) {
                    // COPY tablename FROM: this FROM starts no clause line
                    if !(compound_text == "FROM" && out.last_clause == "COPY") {
                        let last_word = compound_text
                            .rfind(' ')
                            .map_or(compound_text.as_str(), |sp| &compound_text[sp + 1..])
                            .to_string();
                        let is_with = compound_text == "WITH" || compound_text == "WITH RECURSIVE";
                        let text = self.apply_case(&compound_text, &original_text, true);
                        out.emit_clause(&text, compound_text, last_word);
                        // the CTE name stays on the line of WITH
                        if is_with {
                            out.after_clause = false;
                        }
                        i += 1 + extra;
                        continue;
                    }
                }

                let upper_text = upper(&tok.text);
                if upper_text == "BETWEEN" {
                    out.in_between = true;
                }
                if upper_text == "AND" || upper_text == "OR" {
                    // the AND of BETWEEN, and AND/OR inside parentheses without clauses,
                    // are part of an expression rather than conjunctions of a clause
                    let between_and = upper_text == "AND" && out.in_between;
                    let inside_expression_parens = out.paren_stack.last().is_some_and(|paren| !paren.has_clauses);
                    if between_and || inside_expression_parens {
                        if between_and {
                            out.in_between = false;
                        }
                        out.write_space();
                    } else {
                        if !out.at_line_start {
                            out.write_newline();
                        }
                        out.write_indent(out.content_indent());
                        out.after_clause = false;
                    }
                    out.result.push_str(&self.apply_case(&upper_text, &tok.text, true));
                    out.at_line_start = false;
                    out.prev_was_keyword = true;
                    out.prev_keyword = upper_text;
                    i += 1;
                    continue;
                }

                out.start_content();
                out.result.push_str(&self.apply_case(&upper_text, &tok.text, false));
                out.at_line_start = false;
                out.prev_was_keyword = true;
                out.prev_keyword = upper_text;
                i += 1;
                continue;
            }

            out.start_content();
            out.result.push_str(&tok.text);
            out.at_line_start = false;
            out.prev_was_keyword = false;
            out.prev_keyword.clear();
            i += 1;
        }
        out.result
    }

    /// Phase 2 (`InlineStructLiterals`): a struct literal spread over lines goes back
    /// on one line when that fits within the threshold.
    fn inline_struct_literals(&self, formatted: &str) -> String {
        if self.config.inline_threshold == 0 {
            return formatted.to_string();
        }
        let lines = split_lines(formatted);
        let mut out = Vec::with_capacity(lines.len());
        let mut i = 0;
        while i < lines.len() {
            let line = &lines[i];
            let trimmed = trim_left(line);
            if trimmed.ends_with('{') {
                let close_line = (i + 1..lines.len()).find(|&close| trim_left(&lines[close]) == "}");
                if let Some(close_line) = close_line.filter(|&close| close > i + 1) {
                    let flat = lines[i + 1..close_line]
                        .iter()
                        .map(|line| trim_left(line))
                        .collect::<Vec<_>>()
                        .join(" ");
                    let merged = format!("{line} {flat} }}");
                    if render_width(&merged) <= self.config.inline_threshold {
                        out.push(merged);
                        i = close_line + 1;
                        continue;
                    }
                }
            }
            out.push(line.clone());
            i += 1;
        }
        join_lines(&out)
    }

    /// Phase 3 (`MergeShortClauses`): a clause keyword line joins its content lines
    /// when the content is simple (no nested clauses) and the line fits.
    fn merge_short_clauses(&self, formatted: &str) -> String {
        if self.config.inline_threshold == 0 {
            return formatted.to_string();
        }
        let lines = split_lines(formatted);
        let mut out = Vec::with_capacity(lines.len());
        let mut i = 0;
        while i < lines.len() {
            let line = &lines[i];
            let clause_ind = leading_spaces(line);
            let trimmed = trim_left(line);

            if !trimmed.is_empty() && is_clause_keyword_line(trimmed) {
                let content_ind = clause_ind + self.config.indent_size;
                let mut is_simple = true;
                let mut j = i + 1;
                let mut content_end = i + 1;
                while j < lines.len() {
                    let cline = &lines[j];
                    let ctrimmed = trim_left(cline);
                    if ctrimmed.is_empty() {
                        break;
                    }
                    let cind = leading_spaces(cline);
                    if cind <= clause_ind {
                        break;
                    }
                    if cind > content_ind || is_clause_keyword_line(ctrimmed) {
                        is_simple = false;
                        break;
                    }
                    content_end = j + 1;
                    if cline.contains('\n') {
                        break;
                    }
                    j += 1;
                }

                if is_simple && content_end > i + 1 {
                    // a line with a -- comment can only be the last content line: the
                    // comment would swallow the text after it on the merged line
                    let has_inner_comment = (i + 1..content_end - 1).any(|k| lines[k].contains("--"));
                    if !has_inner_comment {
                        let flat = lines[i + 1..content_end]
                            .iter()
                            .map(|line| trim_left(line))
                            .collect::<Vec<_>>()
                            .join(" ");
                        let merged = format!("{}{trimmed} {flat}", spaces(clause_ind));
                        // one content line is always merged: splitting saves no space
                        let single_content = content_end == i + 2;
                        if single_content || render_width(&merged) <= self.config.inline_threshold {
                            out.push(merged);
                            i = content_end;
                            continue;
                        }
                    }
                }

                // CREATE and COPY keep at least the name on the keyword's line
                if i + 1 < lines.len() {
                    let upper_trimmed = upper(trimmed);
                    if upper_trimmed.starts_with("CREATE") || upper_trimmed == "COPY" {
                        let next = &lines[i + 1];
                        if leading_spaces(next) > clause_ind {
                            out.push(format!("{}{trimmed} {}", spaces(clause_ind), trim_left(next)));
                            i += 2;
                            continue;
                        }
                    }
                }
            }
            out.push(line.clone());
            i += 1;
        }
        join_lines(&out)
    }

    /// Phase 4 (`CollapseFirstCondition`): the first predicate of a multiline WHERE or
    /// HAVING moves onto the keyword's line, and the AND/OR lines after it align with it.
    fn collapse_first_condition(&self, formatted: &str) -> String {
        if self.config.inline_threshold == 0 {
            return formatted.to_string();
        }
        let lines = split_lines(formatted);
        let mut out = Vec::with_capacity(lines.len());
        let mut i = 0;
        while i < lines.len() {
            let line = &lines[i];
            let clause_ind = leading_spaces(line);
            let trimmed = trim_left(line);
            // `IsConditionClauseLine`
            let upper_trimmed = upper(trimmed);
            if upper_trimmed != "WHERE" && upper_trimmed != "HAVING" {
                out.push(line.clone());
                i += 1;
                continue;
            }

            let content_ind = clause_ind + self.config.indent_size;
            let mut is_simple = true;
            let mut j = i + 1;
            while j < lines.len() {
                if trim_left(&lines[j]).is_empty() {
                    break;
                }
                let cind = leading_spaces(&lines[j]);
                if cind <= clause_ind {
                    break;
                }
                if cind > content_ind {
                    is_simple = false;
                    break;
                }
                j += 1;
            }
            let content_count = j - (i + 1);
            if !is_simple || content_count == 0 {
                out.push(line.clone());
                i += 1;
                continue;
            }

            let merged_first = format!("{}{trimmed} {}", spaces(clause_ind), trim_left(&lines[i + 1]));
            if render_width(&merged_first) > self.config.inline_threshold {
                out.push(line.clone());
                i += 1;
                continue;
            }
            out.push(merged_first);
            for content in &lines[i + 2..j] {
                let ctrimmed = trim_left(content);
                // `StartsWithConjunction`
                let upper_content = upper(ctrimmed);
                if upper_content.starts_with("AND ") || upper_content.starts_with("OR ") {
                    out.push(format!("{}{ctrimmed}", spaces(clause_ind + 2)));
                } else {
                    out.push(content.clone());
                }
            }
            i = j;
        }
        join_lines(&out)
    }

    /// Phase 5 (`ExpandTableDefinition`): the column list of CREATE TABLE, one column
    /// per line; handles `CREATE TABLE t(a, b)` on one line and the keyword line followed
    /// by `t(a, b)`.
    fn expand_table_definition(&self, formatted: &str) -> String {
        let lines = split_lines(formatted);
        let mut out = Vec::with_capacity(lines.len() + 16);
        let mut i = 0;
        while i < lines.len() {
            let line = &lines[i];
            let indent = leading_spaces(line);
            let trimmed = trim_left(line);
            let upper_trimmed = upper(trimmed);
            let prefix_len = match_create_table_prefix(&upper_trimmed);
            if prefix_len == 0 {
                out.push(line.clone());
                i += 1;
                continue;
            }

            // CREATE TABLE ... AS SELECT has no column list
            let after_prefix = &upper_trimmed[prefix_len..];
            if let Some(as_pos) = after_prefix.find(" AS") {
                let end_pos = as_pos + 3;
                if end_pos == after_prefix.len() || after_prefix.as_bytes()[end_pos] == b' ' {
                    out.push(line.clone());
                    i += 1;
                    continue;
                }
            }

            let paren_pos = find_open_paren(line, indent + prefix_len);
            let prefix_part;
            let col_list;
            let suffix;
            let mut consumed_next = false;
            if let Some(paren_pos) = paren_pos {
                // CREATE TABLE ... tablename(cols) on one line
                let Some(close_pos) = find_matching_close(line, paren_pos) else {
                    out.push(line.clone());
                    i += 1;
                    continue;
                };
                prefix_part = line[..paren_pos].to_string();
                col_list = &line[paren_pos + 1..close_pos];
                suffix = &line[close_pos + 1..];
            } else if i + 1 < lines.len() {
                // the keyword on this line, "tablename(cols)" on the next
                let next_line = &lines[i + 1];
                let Some(next_paren) = find_open_paren(next_line, 0) else {
                    out.push(line.clone());
                    i += 1;
                    continue;
                };
                let Some(close_pos) = find_matching_close(next_line, next_paren) else {
                    out.push(line.clone());
                    i += 1;
                    continue;
                };
                let table_spec = trim_left(&next_line[..next_paren]);
                prefix_part = format!("{}{trimmed} {table_spec}", spaces(indent));
                col_list = &next_line[next_paren + 1..close_pos];
                suffix = &next_line[close_pos + 1..];
                consumed_next = true;
            } else {
                out.push(line.clone());
                i += 1;
                continue;
            }

            let cols = split_top_level_commas(col_list);
            if cols.len() <= 1 {
                out.push(format!("{prefix_part}({col_list}){suffix}"));
            } else {
                let col_indent = spaces(indent + self.config.indent_size);
                out.push(format!("{prefix_part}("));
                for (c, col) in cols.iter().enumerate() {
                    let comma = if c + 1 < cols.len() { "," } else { "" };
                    out.push(format!("{col_indent}{col}{comma}"));
                }
                out.push(format!("{}){suffix}", spaces(indent)));
            }
            i += if consumed_next { 2 } else { 1 };
        }
        join_lines(&out)
    }

    /// Phase 6 (`ExpandCaseExpressions`): a line over the threshold with a CASE ... END
    /// gets one WHEN/ELSE branch per line, until nothing changes.
    fn expand_case_expressions(&self, formatted: &str) -> String {
        if self.config.inline_threshold == 0 {
            return formatted.to_string();
        }
        let mut lines = split_lines(formatted);
        let mut changed = true;
        while changed {
            changed = false;
            let mut out = Vec::with_capacity(lines.len());
            for line in &lines {
                if render_width(line) <= self.config.inline_threshold {
                    out.push(line.clone());
                    continue;
                }
                let line_indent = leading_spaces(line);
                let Some(case_pos) = find_keyword_any(line, 0, "CASE") else {
                    out.push(line.clone());
                    continue;
                };
                let Some(end_pos) = find_case_end(line, case_pos) else {
                    out.push(line.clone());
                    continue;
                };
                let between = &line[case_pos + 4..end_pos];
                let branches = split_case_branches(between);
                if branches.len() < 2 {
                    out.push(line.clone());
                    continue;
                }
                changed = true;

                let prefix = &line[..case_pos];
                let prefix_end = prefix.trim_end_matches(' ').len();
                let end_kw = &line[end_pos..end_pos + 3];
                let suffix = &line[end_pos + 3..];
                if prefix_end > 0 && prefix.as_bytes()[prefix_end - 1] == b'(' {
                    // CASE right after '(': break after the '(' and indent CASE inside
                    let case_indent = line_indent + self.config.indent_size;
                    let branch_indent = spaces(case_indent + self.config.indent_size);
                    out.push(prefix[..prefix_end].to_string());
                    out.push(format!("{}CASE", spaces(case_indent)));
                    for branch in &branches {
                        out.push(format!("{branch_indent}{branch}"));
                    }
                    out.push(format!("{}{end_kw}{suffix}", spaces(case_indent)));
                } else {
                    // expand in place, indenting from the CASE position
                    let branch_indent = spaces(case_pos + self.config.indent_size);
                    out.push(line[..case_pos + 4].to_string());
                    for branch in &branches {
                        out.push(format!("{branch_indent}{branch}"));
                    }
                    out.push(format!("{}{end_kw}{suffix}", spaces(case_pos)));
                }
            }
            lines = out;
        }
        join_lines(&lines)
    }

    /// Phase 7 (`ExpandLongParenLists`): a line over the threshold breaks its longest
    /// parenthesized comma list into one value per line, until nothing changes.
    fn expand_long_paren_lists(&self, formatted: &str) -> String {
        if self.config.inline_threshold == 0 {
            return formatted.to_string();
        }
        let mut lines = split_lines(formatted);
        let mut changed = true;
        while changed {
            changed = false;
            let mut out = Vec::with_capacity(lines.len());
            for line in &lines {
                if render_width(line) <= self.config.inline_threshold {
                    out.push(line.clone());
                    continue;
                }
                let Some(open_paren) = find_longest_paren_list(line, 0) else {
                    out.push(line.clone());
                    continue;
                };
                let Some(close_paren) = find_matching_close(line, open_paren) else {
                    out.push(line.clone());
                    continue;
                };
                let values = split_top_level_commas(&line[open_paren + 1..close_paren]);
                if values.len() <= 1 {
                    out.push(line.clone());
                    continue;
                }
                changed = true;
                // the first line ends in '('; the last value line ends in ')' and the rest
                out.push(line[..=open_paren].to_string());
                let suffix = &line[close_paren..];
                let value_indent = spaces(leading_spaces(line) + self.config.indent_size);
                for (v, value) in values.iter().enumerate() {
                    let tail = if v + 1 < values.len() { "," } else { suffix };
                    out.push(format!("{value_indent}{value}{tail}"));
                }
            }
            lines = out;
        }
        join_lines(&lines)
    }
}

/// The first '(' at or after `from` outside literals and comments.
fn find_open_paren(line: &str, from: usize) -> Option<usize> {
    let tokens = tokenize(line);
    let bytes = line.as_bytes();
    let mut token_idx = 0;
    let mut k = from;
    while k < bytes.len() {
        if !skip_non_code_token(&tokens, &mut token_idx, &mut k) && bytes[k] == b'(' {
            return Some(k);
        }
        k += 1;
    }
    None
}

/// `SQLFormatter::SplitTopLevelCommas`: the parts of `s` between commas outside parens,
/// literals and comments, trimmed of spaces; empty parts are dropped.
fn split_top_level_commas(s: &str) -> Vec<String> {
    fn push_trimmed(parts: &mut Vec<String>, part: &str) {
        let part = part.trim_matches(' ');
        if !part.is_empty() {
            parts.push(part.to_string());
        }
    }
    let mut parts = Vec::new();
    let mut depth = 0i64;
    let tokens = tokenize(s);
    let bytes = s.as_bytes();
    let mut token_idx = 0;
    let mut start = 0;
    let mut k = 0;
    while k < bytes.len() {
        let c = bytes[k];
        if !skip_non_code_token(&tokens, &mut token_idx, &mut k) {
            if c == b'(' {
                depth += 1;
            } else if c == b')' {
                depth -= 1;
            } else if c == b',' && depth == 0 {
                push_trimmed(&mut parts, &s[start..k]);
                start = k + 1;
            }
        }
        k += 1;
    }
    push_trimmed(&mut parts, &s[start..]);
    parts
}

/// `SQLFormatter::FindMatchingClose`: the ')' matching the '(' at `open_pos`.
fn find_matching_close(s: &str, open_pos: usize) -> Option<usize> {
    let mut depth = 0i64;
    let tokens = tokenize(s);
    let bytes = s.as_bytes();
    let mut token_idx = 0;
    let mut k = open_pos;
    while k < bytes.len() {
        let c = bytes[k];
        if !skip_non_code_token(&tokens, &mut token_idx, &mut k) {
            if c == b'(' {
                depth += 1;
            } else if c == b')' {
                depth -= 1;
                if depth == 0 {
                    return Some(k);
                }
            }
        }
        k += 1;
    }
    None
}

/// `SQLFormatter::MatchCreateTablePrefix`: the length of a
/// `CREATE [OR REPLACE] [TEMP|TEMPORARY] TABLE` prefix of `upper_trimmed`, or 0.
fn match_create_table_prefix(upper_trimmed: &str) -> usize {
    const PREFIXES: &[&str] = &[
        "CREATE OR REPLACE TEMPORARY TABLE",
        "CREATE OR REPLACE TEMP TABLE",
        "CREATE OR REPLACE TABLE",
        "CREATE TEMPORARY TABLE",
        "CREATE TEMP TABLE",
        "CREATE TABLE",
    ];
    for prefix in PREFIXES {
        if let Some(rest) = upper_trimmed.strip_prefix(prefix)
            && matches!(rest.as_bytes().first(), None | Some(b' ' | b'('))
        {
            return prefix.len();
        }
    }
    0
}

fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// `SQLFormatter::MatchKeywordAt`: `s[pos..]` starts with the uppercase `keyword` (any
/// case), with no identifier characters on either side.
fn match_keyword_at(s: &str, pos: usize, keyword: &str) -> bool {
    let bytes = s.as_bytes();
    let klen = keyword.len();
    if pos + klen > bytes.len() {
        return false;
    }
    if !bytes[pos..pos + klen]
        .iter()
        .zip(keyword.bytes())
        .all(|(&byte, kw)| byte.to_ascii_uppercase() == kw)
    {
        return false;
    }
    if pos + klen < bytes.len() && is_identifier_byte(bytes[pos + klen]) {
        return false;
    }
    if pos > 0 && is_identifier_byte(bytes[pos - 1]) {
        return false;
    }
    true
}

/// `SQLFormatter::FindKeywordAny`: the first `keyword` at or after `from_pos` outside
/// literals and comments (inside parentheses too, so `sum(CASE ...)` is found).
fn find_keyword_any(s: &str, from_pos: usize, keyword: &str) -> Option<usize> {
    let tokens = tokenize(s);
    let mut token_idx = 0;
    let mut k = from_pos;
    while k < s.len() {
        if !skip_non_code_token(&tokens, &mut token_idx, &mut k) && match_keyword_at(s, k, keyword) {
            return Some(k);
        }
        k += 1;
    }
    None
}

/// `SQLFormatter::FindCaseEnd`: the END closing the CASE at `case_pos`, counting nested
/// CASE ... END pairs.
fn find_case_end(s: &str, case_pos: usize) -> Option<usize> {
    let mut depth = 0i64;
    let tokens = tokenize(s);
    let mut token_idx = 0;
    let mut k = case_pos;
    while k < s.len() {
        if skip_non_code_token(&tokens, &mut token_idx, &mut k) {
            k += 1;
            continue;
        }
        if match_keyword_at(s, k, "CASE") {
            depth += 1;
            k += 4;
            continue;
        }
        if match_keyword_at(s, k, "END") {
            depth -= 1;
            if depth == 0 {
                return Some(k);
            }
            k += 3;
            continue;
        }
        k += 1;
    }
    None
}

/// `SQLFormatter::SplitCaseBranches`: the text between CASE and END split before every
/// WHEN and ELSE outside parentheses and nested CASEs.
fn split_case_branches(content: &str) -> Vec<String> {
    fn push_trimmed_end(branches: &mut Vec<String>, content: &str, start: usize, end: usize) {
        let branch = content[start..end].trim_end_matches(' ');
        if !branch.is_empty() {
            branches.push(branch.to_string());
        }
    }
    let mut branches = Vec::new();
    let mut paren_depth = 0i64;
    let mut case_depth = 0i64;
    let tokens = tokenize(content);
    let bytes = content.as_bytes();
    let mut token_idx = 0;
    let mut start = leading_spaces(content);
    let mut k = start;
    while k < bytes.len() {
        let c = bytes[k];
        if skip_non_code_token(&tokens, &mut token_idx, &mut k) {
            k += 1;
            continue;
        }
        if c == b'(' {
            paren_depth += 1;
            k += 1;
            continue;
        }
        if c == b')' {
            paren_depth -= 1;
            k += 1;
            continue;
        }
        if paren_depth == 0 {
            if match_keyword_at(content, k, "CASE") {
                case_depth += 1;
                k += 4;
                continue;
            }
            if match_keyword_at(content, k, "END") {
                case_depth -= 1;
                k += 3;
                continue;
            }
            if case_depth == 0 && (match_keyword_at(content, k, "WHEN") || match_keyword_at(content, k, "ELSE")) {
                if k > start {
                    push_trimmed_end(&mut branches, content, start, k);
                }
                start = k;
            }
        }
        k += 1;
    }
    push_trimmed_end(&mut branches, content, start, content.len());
    branches
}

/// `SQLFormatter::FindLongestParenList`: the top-level '(' whose comma list (of more
/// than one item) spans the most bytes.
fn find_longest_paren_list(line: &str, from_pos: usize) -> Option<usize> {
    let mut best_pos = None;
    let mut best_len = 0;
    let tokens = tokenize(line);
    let bytes = line.as_bytes();
    let mut token_idx = 0;
    let mut depth = 0i64;
    let mut k = from_pos;
    while k < bytes.len() {
        let c = bytes[k];
        if !skip_non_code_token(&tokens, &mut token_idx, &mut k) {
            if c == b'(' && depth == 0 {
                if let Some(close) = find_matching_close(line, k) {
                    let span = close - k;
                    if span > best_len && split_top_level_commas(&line[k + 1..close]).len() > 1 {
                        best_len = span;
                        best_pos = Some(k);
                    }
                    // past this paren group
                    k = close;
                }
            } else if c == b'(' {
                depth += 1;
            } else if c == b')' {
                depth -= 1;
            }
        }
        k += 1;
    }
    best_pos
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(sql: &str) -> String {
        format_sql(sql, &FormatterConfig::default())
    }

    #[test]
    fn short_queries_stay_on_one_line() {
        assert_eq!(format("select a, b from t where x = 1"), "SELECT a, b\nFROM t\nWHERE x = 1");
    }

    #[test]
    fn parameters_keep_their_spelling() {
        assert_eq!(
            format("select $customer, $MiXeD, $select, $year, $1"),
            "SELECT $customer, $MiXeD, $select, $year, $1"
        );
    }

    #[test]
    fn multiline_without_inlining() {
        let config = FormatterConfig {
            inline_threshold: 0,
            ..FormatterConfig::default()
        };
        assert_eq!(
            format_sql("select $select from t where id=$1", &config),
            "SELECT\n    $select\nFROM\n    t\nWHERE\n    id = $1"
        );
    }
}
