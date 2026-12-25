//! The PEG tokenizer (DuckDB's `Tokenizer`, `src/parser/peg/tokenizer/base_tokenizer.cpp`),
//! with the behaviors of `parser_tokenizer.cpp` (`ParserTokenizerBehavior`: the parser's,
//! which reports unterminated literals) and `highlight_tokenizer.cpp`
//! (`HighlightTokenizerBehavior`: the shell's and `Parser::Tokenize`'s).
//!
//! The tokenizer splits SQL into typed tokens ([`MatcherToken`]): keywords and identifiers,
//! string and number literals, operators and `;` terminators. Comments are dropped, but a
//! token remembers whether a newline or a block comment preceded it (string literals on
//! consecutive lines concatenate). A sentinel `END_OF_INPUT` token ends every input.

use roastedduck_common::{Error, Result};

use super::keyword_helper::KeywordHelper;
use super::literal_table::LiteralInfo;

/// The kind of a token (DuckDB's `TokenType`, `token_type.hpp`). Identifier tokens are
/// re-typed by the matcher that consumes them (a table name, a column name, ...).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TokenType {
    Invalid,
    Keyword,
    StringLiteral,
    NumberLiteral,
    Operator,
    Identifier,
    Comment,
    Terminator,
    CatalogName,
    SchemaName,
    TableName,
    TypeName,
    ColumnName,
    ScalarFunction,
    TableFunction,
    PragmaFunction,
    SettingName,
    /// `TOKEN_ERROR`.
    TokenError,
    /// The sentinel at the real end of the input, consumed by `EndOfInput`.
    EndOfInput,
    /// The sentinel at the cursor in autocomplete mode.
    EndOfInputAutocomplete,
}

impl TokenType {
    /// `TokenTypeToString`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Keyword => "KEYWORD",
            Self::StringLiteral => "STRING_LITERAL",
            Self::NumberLiteral => "NUMBER_LITERAL",
            Self::Operator => "OPERATOR",
            Self::Identifier => "IDENTIFIER",
            Self::Comment => "COMMENT",
            Self::Terminator => "TERMINATOR",
            Self::TokenError => "ERROR",
            Self::CatalogName => "CATALOG_NAME",
            Self::SchemaName => "SCHEMA_NAME",
            Self::TableName => "TABLE_NAME",
            Self::TypeName => "TYPE_NAME",
            Self::ColumnName => "COLUMN_NAME",
            Self::ScalarFunction => "SCALAR_FUNCTION",
            Self::TableFunction => "TABLE_FUNCTION",
            Self::PragmaFunction => "PRAGMA_FUNCTION",
            Self::SettingName => "SETTING_NAME",
            Self::EndOfInput => "END_OF_INPUT",
            Self::EndOfInputAutocomplete => "END_OF_INPUT_AUTOCOMPLETE",
            Self::Invalid => "UNKNOWN",
        }
    }
}

/// The classes a token can belong to for FIRST-set filtering (DuckDB's
/// `MatcherTokenClass`).
pub mod token_class {
    pub const WORD: u8 = 1;
    pub const OPERATOR: u8 = 2;
    /// An operator without a precedence level of its own in the grammar.
    pub const GENERIC_OPERATOR: u8 = 4;
    pub const STRING: u8 = 8;
    pub const NUMBER: u8 = 16;
}

/// `ComputeMatcherTokenClass`.
pub fn compute_matcher_token_class(ty: TokenType, text: &str) -> u8 {
    match ty {
        TokenType::Keyword | TokenType::Identifier => token_class::WORD,
        // string literals are also accepted in identifier positions (table and file names)
        TokenType::StringLiteral => token_class::STRING | token_class::WORD,
        TokenType::NumberLiteral => token_class::NUMBER,
        TokenType::Operator => {
            if text.as_bytes().first().is_some_and(|c| !character_is_operator(*c)) {
                return 0;
            }
            if super::matcher::operator_has_special_precedence(text) {
                return token_class::OPERATOR;
            }
            token_class::OPERATOR | token_class::GENERIC_OPERATOR
        }
        _ => 0,
    }
}

/// One token (DuckDB's `MatcherToken`).
#[derive(Clone, Debug)]
pub struct MatcherToken {
    pub ty: TokenType,
    pub text: String,
    /// The byte offset of the token in the query.
    pub offset: usize,
    /// The length of the token text in bytes.
    pub length: usize,
    /// A literal or quoted identifier the input ended in.
    pub unterminated: bool,
    pub preceded_by_newline: bool,
    pub preceded_by_block_comment: bool,
    /// The `token_class` bits, fixed at tokenization.
    pub token_class: u8,
    /// The grammar literal the text spells, if any (`GetLiteralInfo`, computed when the
    /// tokens are handed to a [`super::token_iterator::TokenIterator`]).
    pub literal: LiteralInfo,
}

impl MatcherToken {
    pub fn new(text: impl Into<String>, offset: usize, ty: TokenType) -> Self {
        Self::with_unterminated(text, offset, ty, false)
    }

    pub fn with_unterminated(text: impl Into<String>, offset: usize, ty: TokenType, unterminated: bool) -> Self {
        let text = text.into();
        let token_class = compute_matcher_token_class(ty, &text);
        Self {
            ty,
            length: text.len(),
            text,
            offset,
            unterminated,
            preceded_by_newline: false,
            preceded_by_block_comment: false,
            token_class,
            literal: LiteralInfo::default(),
        }
    }
}

/// The state of the tokenizer (DuckDB's `TokenizeState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenizeState {
    Standard,
    SingleLineComment,
    MultiLineComment,
    QuotedIdentifier,
    StringLiteral,
    Keyword,
    Numeric,
    Operator,
    DollarQuotedString,
}

/// What the tokens are collected for (the subclasses of DuckDB's `TokenizerBehavior`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BehaviorKind {
    /// `TokenizerBehavior`: statement ends are dropped.
    Base,
    /// `ParserTokenizerBehavior`: `;` becomes a terminator token, unterminated literals,
    /// identifiers and comments and empty quoted identifiers are syntax errors.
    Parser,
    /// `HighlightTokenizerBehavior`: every token is kept as it is, `;` included.
    Highlight,
    /// The autocomplete behavior: like the base one, but the input ends in an
    /// `END_OF_INPUT_AUTOCOMPLETE` sentinel and the trailing word is kept as it is.
    Autocomplete,
}

/// Collects the tokens of one input (DuckDB's `TokenizerBehavior` and its subclasses).
#[derive(Debug)]
pub struct TokenizerBehavior<'s> {
    pub sql: &'s str,
    pub tokens: Vec<MatcherToken>,
    pub kind: BehaviorKind,
    /// `AutoCompleteTokenizerBehavior`: the word being completed (not a token) and where it
    /// starts, and whether it is inside a string (which suggests file names).
    pub last_word: String,
    pub last_pos: usize,
    pub suggest_file_name: bool,
    has_block_comment: bool,
    last_block_comment_position: usize,
}

impl<'s> TokenizerBehavior<'s> {
    pub const fn new(sql: &'s str, kind: BehaviorKind) -> Self {
        Self {
            sql,
            tokens: Vec::new(),
            kind,
            last_word: String::new(),
            last_pos: 0,
            suggest_file_name: false,
            has_block_comment: false,
            last_block_comment_position: 0,
        }
    }

    /// The text of `sql[start..end]`. Token boundaries fall on ASCII bytes, so the slice is
    /// valid UTF-8 whenever the input is; DuckDB copies bytes either way.
    fn substring(&self, start: usize, end: usize) -> String {
        self.sql.get(start..end).map_or_else(
            || String::from_utf8_lossy(&self.sql.as_bytes()[start..end]).into_owned(),
            str::to_owned,
        )
    }

    /// `PushToken`.
    pub fn push_token(&mut self, start: usize, end: usize, ty: TokenType, unterminated: bool) -> Result<()> {
        let sql = self.sql.as_bytes();
        if self.kind == BehaviorKind::Parser {
            if ty == TokenType::Comment && unterminated {
                let comment = self.substring(start, end);
                return Err(syntax_error(
                    format!("unterminated /* comment at or near \"{comment}\""),
                    start,
                ));
            }
            if ty == TokenType::Identifier
                && end == start + 2
                && ((sql[start] == b'"' && sql[start + 1] == b'"') || (sql[start] == b'`' && sql[start + 1] == b'`'))
            {
                return Err(syntax_error("zero-length delimited identifier", start));
            }
        }
        if self.kind == BehaviorKind::Highlight {
            if start < end {
                let text = self.substring(start, end);
                self.tokens
                    .push(MatcherToken::with_unterminated(text, start, ty, unterminated));
            }
            return Ok(());
        }
        if ty == TokenType::Comment {
            if end >= start + 2 && sql[start] == b'/' && sql[start + 1] == b'*' {
                self.has_block_comment = true;
                self.last_block_comment_position = start;
            }
            return Ok(());
        }
        if start >= end {
            return Ok(());
        }
        let text = self.substring(start, end);
        self.tokens
            .push(MatcherToken::with_unterminated(text, start, ty, unterminated));
        let count = self.tokens.len();
        if count < 2 {
            return Ok(());
        }
        let previous = &self.tokens[count - 2];
        let previous_end = previous.offset + previous.length;
        let block_comment = self.has_block_comment
            && self.last_block_comment_position >= previous_end
            && self.last_block_comment_position < start;
        let newline = sql[previous_end.min(start)..start]
            .iter()
            .any(|c| matches!(c, b'\n' | b'\r'));
        let last = &mut self.tokens[count - 1];
        if block_comment {
            last.preceded_by_block_comment = true;
        }
        if newline {
            last.preceded_by_newline = true;
        }
        Ok(())
    }

    /// `OnStatementEnd`.
    fn on_statement_end(&mut self, pos: usize) {
        match self.kind {
            BehaviorKind::Parser | BehaviorKind::Highlight => {
                // statement boundaries are found by the grammar (TopLevelStatement), not here
                self.tokens.push(MatcherToken::new(";", pos, TokenType::Terminator));
            }
            // `AutoCompleteTokenizerBehavior`: only the statement being completed counts
            BehaviorKind::Autocomplete => self.tokens.clear(),
            BehaviorKind::Base => {}
        }
    }

    /// `OnLastToken`.
    fn on_last_token(
        &mut self,
        keyword_helper: &KeywordHelper,
        mut state: TokenizeState,
        last_word: String,
        last_pos: usize,
    ) -> Result<()> {
        if self.kind == BehaviorKind::Autocomplete {
            // `AutoCompleteTokenizerBehavior::OnLastToken`: the trailing word is what is being
            // completed; inside a string it is a file name
            if tokenize_state_to_type(state) == TokenType::StringLiteral {
                self.suggest_file_name = true;
            }
            let (word, pos) = match last_word.strip_prefix('\'') {
                Some(rest) => (rest.to_owned(), last_pos + 1),
                None => (last_word, last_pos),
            };
            self.last_word = word;
            self.last_pos = pos;
            return Ok(());
        }
        if self.kind == BehaviorKind::Parser {
            match state {
                TokenizeState::StringLiteral => {
                    return Err(syntax_error("unterminated string literal", last_pos));
                }
                TokenizeState::QuotedIdentifier => {
                    return Err(syntax_error("unterminated quoted identifier", last_pos));
                }
                _ => {}
            }
        }
        if last_word.is_empty() {
            return Ok(());
        }
        if state == TokenizeState::Keyword && !keyword_helper.is_keyword(&last_word) {
            state = TokenizeState::Standard;
        }
        let unterminated = is_unterminated_state(state);
        self.tokens.push(MatcherToken::with_unterminated(
            last_word,
            last_pos,
            tokenize_state_to_type(state),
            unterminated,
        ));
        Ok(())
    }

    /// `GetTerminator`: the sentinel of a clean end of the input.
    const fn terminator(&self) -> TokenType {
        match self.kind {
            BehaviorKind::Autocomplete => TokenType::EndOfInputAutocomplete,
            _ => TokenType::EndOfInput,
        }
    }
}

/// `ParserException::SyntaxError(sql, message, offset)`.
fn syntax_error(message: impl Into<String>, offset: usize) -> Error {
    crate::peg::syntax_error(message.into(), offset, None)
}

/// `Tokenizer::IsSingleByteOperator`.
pub const fn is_single_byte_operator(c: u8) -> bool {
    matches!(
        c,
        b'(' | b')' | b'{' | b'}' | b'[' | b']' | b',' | b':' | b'?' | b'$' | b'#'
    )
}

/// `Tokenizer::CharacterIsInitialNumber`.
pub const fn character_is_initial_number(c: u8) -> bool {
    c.is_ascii_digit() || c == b'.'
}

/// `Tokenizer::CharacterIsSpecialStringCharacter`: the prefix of `N'..'`, `X'..'`, `E'..'`
/// and `B'..'` strings.
const fn character_is_special_string_character(c: u8) -> bool {
    matches!(c, b'N' | b'n' | b'X' | b'x' | b'E' | b'e' | b'B' | b'b')
}

/// `Tokenizer::CharacterIsNumber`.
pub const fn character_is_number(c: u8) -> bool {
    character_is_initial_number(c) || matches!(c, b'e' | b'E' | b'_')
}

/// `Tokenizer::CharacterIsScientific`.
pub const fn character_is_scientific(c: u8) -> bool {
    matches!(c, b'e' | b'E')
}

/// `Tokenizer::CharacterIsControlFlow`.
const fn character_is_control_flow(c: u8) -> bool {
    matches!(c, b'\'' | b';' | b'"' | b'.')
}

/// `StringUtil::CharacterIsSpace`.
pub const fn character_is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// `StringUtil::CharacterIsOperator`.
pub const fn string_util_is_operator(c: u8) -> bool {
    if c == b'_' {
        return false;
    }
    matches!(c, b'!'..=b'/' | b':'..=b'@' | b'['..=b'`' | b'{'..=b'~')
}

/// `Tokenizer::CharacterIsKeyword`: bytes that continue a word (every non-ASCII byte
/// does).
pub const fn character_is_keyword(c: u8) -> bool {
    !is_single_byte_operator(c) && !string_util_is_operator(c) && !character_is_space(c) && !character_is_control_flow(c)
}

/// `Tokenizer::CharacterIsOperator`.
pub const fn character_is_operator(c: u8) -> bool {
    matches!(
        c,
        b'+' | b'-' | b'*' | b'/' | b'%' | b'^' | b'<' | b'>' | b'=' | b'~' | b'!' | b'@' | b'&' | b'|'
    )
}

/// `Tokenizer::IsValidDollarTagCharacter`.
const fn is_valid_dollar_tag_character(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}

/// `Tokenizer::TokenizeStateToType`.
const fn tokenize_state_to_type(state: TokenizeState) -> TokenType {
    match state {
        TokenizeState::Standard | TokenizeState::QuotedIdentifier => TokenType::Identifier,
        TokenizeState::SingleLineComment | TokenizeState::MultiLineComment => TokenType::Comment,
        TokenizeState::StringLiteral | TokenizeState::DollarQuotedString => TokenType::StringLiteral,
        TokenizeState::Keyword => TokenType::Keyword,
        TokenizeState::Numeric => TokenType::NumberLiteral,
        TokenizeState::Operator => TokenType::Operator,
    }
}

/// `Tokenizer::IsUnterminatedState`.
const fn is_unterminated_state(state: TokenizeState) -> bool {
    matches!(
        state,
        TokenizeState::StringLiteral | TokenizeState::QuotedIdentifier | TokenizeState::DollarQuotedString
    )
}

/// `Tokenizer::IsQuotedIdentifierDelimiter`: double quotes, and backticks as in several
/// other dialects.
const fn is_quoted_identifier_delimiter(c: u8) -> bool {
    c == b'"' || c == b'`'
}

/// `Tokenizer::IsCompoundColonToken`: `::` and `:=`.
fn is_compound_colon_token(sql: &[u8], pos: usize) -> Option<usize> {
    if pos + 1 >= sql.len() || sql[pos] != b':' {
        return None;
    }
    if sql[pos + 1] != b':' && sql[pos + 1] != b'=' {
        return None;
    }
    Some(2)
}

/// `SkipTokenizerBytes`: skips an ordinary run, leaving its first special byte (or the
/// final input byte) to the state machine.
fn skip_tokenizer_bytes(sql: &[u8], mut pos: usize, first: u8, second: u8) -> usize {
    let end = sql.len() - 1;
    while pos < end && sql[pos] != first && sql[pos] != second {
        pos += 1;
    }
    pos
}

/// `Tokenizer::PushOperatorToken`: PostgreSQL's rule that an operator cannot end in `+`
/// or `-` unless it contains one of ``~ ! @ # % ^ & | ` ?``.
fn push_operator_token(behavior: &mut TokenizerBehavior<'_>, start: usize, end: usize) -> Result<()> {
    let sql = behavior.sql.as_bytes();
    let has_special = sql[start..end].iter().any(|c| {
        matches!(
            c,
            b'~' | b'!' | b'@' | b'#' | b'%' | b'^' | b'&' | b'|' | b'`' | b'?'
        )
    });
    let mut end_pos = end;
    if !has_special {
        while end_pos > start + 1 && (sql[end_pos - 1] == b'+' || sql[end_pos - 1] == b'-') {
            end_pos -= 1;
        }
    }
    behavior.push_token(start, end_pos, TokenType::Operator, false)?;
    for (pos, &byte) in sql.iter().enumerate().take(end).skip(end_pos) {
        behavior
            .tokens
            .push(MatcherToken::new((byte as char).to_string(), pos, TokenType::Operator));
    }
    Ok(())
}

/// `Tokenizer::TokenizeInput`: tokenizes the behavior's input and appends the sentinel.
/// Returns whether autocomplete can be offered (a clean end in autocomplete mode).
pub fn tokenize_input(keyword_helper: &KeywordHelper, behavior: &mut TokenizerBehavior<'_>) -> Result<bool> {
    let clean = tokenize_input_internal(keyword_helper, behavior)?;
    let end = behavior.sql.len();
    if clean {
        let terminator = behavior.terminator();
        behavior.tokens.push(MatcherToken::new("", end, terminator));
        if terminator == TokenType::EndOfInputAutocomplete {
            return Ok(true);
        }
    } else {
        behavior.tokens.push(MatcherToken::new("", end, TokenType::EndOfInput));
    }
    Ok(false)
}

/// `Tokenizer::TokenizeInputInternal`: the state machine. Returns `false` if the input
/// ended inside a comment or a dollar-quoted string.
#[allow(clippy::too_many_lines, reason = "one state machine, like DuckDB's")]
fn tokenize_input_internal(keyword_helper: &KeywordHelper, behavior: &mut TokenizerBehavior<'_>) -> Result<bool> {
    let sql_text = behavior.sql;
    let sql = sql_text.as_bytes();
    let mut state = TokenizeState::Standard;
    let mut last_pos = 0usize;
    let mut escape_string = false;
    let mut quoted_identifier_delimiter = b'"';
    let mut dollar_quote_marker: &[u8] = &[];
    let mut multi_line_comment_depth = 0usize;
    let mut i = 0usize;
    'bytes: while i < sql.len() {
        let mut c = sql[i];
        match state {
            TokenizeState::Standard => 'standard: {
                if c == b'\'' {
                    state = TokenizeState::StringLiteral;
                    last_pos = i;
                    escape_string = false;
                    break 'standard;
                }
                if is_quoted_identifier_delimiter(c) {
                    state = TokenizeState::QuotedIdentifier;
                    quoted_identifier_delimiter = c;
                    last_pos = i;
                    break 'standard;
                }
                if c == b';' {
                    behavior.on_statement_end(i);
                    last_pos = i + 1;
                    break 'standard;
                }
                if c == b'$' {
                    if i + 1 >= sql.len() {
                        // a single dollar at the end
                        break 'standard;
                    }
                    if sql[i + 1].is_ascii_digit() {
                        // $1 is a parameter, not a dollar-quoted string
                        behavior.tokens.push(MatcherToken::new("$", i, TokenType::Operator));
                        break 'standard;
                    }
                    last_pos = i;
                    let mut next_dollar = 0usize;
                    for (idx, byte) in sql.iter().enumerate().skip(i + 1) {
                        if *byte == b'$' {
                            next_dollar = idx;
                            break;
                        }
                        if !is_valid_dollar_tag_character(*byte) {
                            break;
                        }
                    }
                    if next_dollar == 0 {
                        // a $name parameter
                        behavior.tokens.push(MatcherToken::new("$", i, TokenType::Operator));
                        break 'standard;
                    }
                    state = TokenizeState::DollarQuotedString;
                    last_pos = i;
                    i = next_dollar;
                    dollar_quote_marker = &sql[last_pos + 1..i];
                    break 'standard;
                }
                if c == b'-' && i + 1 < sql.len() && sql[i + 1] == b'-' {
                    i += 1;
                    state = TokenizeState::SingleLineComment;
                    break 'standard;
                }
                if c == b'/' && i + 1 < sql.len() && sql[i + 1] == b'*' {
                    i += 1;
                    state = TokenizeState::MultiLineComment;
                    multi_line_comment_depth = 1;
                    break 'standard;
                }
                if character_is_space(c) {
                    last_pos = i + 1;
                    break 'standard;
                }
                if let Some(token_length) = is_compound_colon_token(sql, i) {
                    if i + token_length < sql.len() && character_is_operator(sql[i + token_length]) {
                        state = TokenizeState::Operator;
                        last_pos = i;
                        break 'standard;
                    }
                    behavior.tokens.push(MatcherToken::new(
                        &sql_text[i..i + token_length],
                        last_pos,
                        TokenType::Operator,
                    ));
                    i += token_length - 1;
                    last_pos = i + 1;
                    break 'standard;
                }
                if is_single_byte_operator(c) {
                    behavior
                        .tokens
                        .push(MatcherToken::new((c as char).to_string(), last_pos, TokenType::Operator));
                    last_pos = i + 1;
                    break 'standard;
                }
                // '.' starts a number only as a leading decimal (.5); otherwise it qualifies
                if character_is_initial_number(c) && (c != b'.' || (i + 1 < sql.len() && sql[i + 1].is_ascii_digit())) {
                    state = TokenizeState::Numeric;
                    last_pos = i;
                    break 'standard;
                }
                if c == b'.' {
                    behavior.tokens.push(MatcherToken::new(".", last_pos, TokenType::Operator));
                    last_pos = i + 1;
                    break 'standard;
                }
                if character_is_special_string_character(c) && i + 1 < sql.len() && sql[i + 1] == b'\'' {
                    state = TokenizeState::StringLiteral;
                    last_pos = i;
                    if c == b'E' || c == b'e' {
                        escape_string = true;
                    }
                    i += 1;
                    break 'standard;
                }
                if string_util_is_operator(c) {
                    state = TokenizeState::Operator;
                    last_pos = i;
                    break 'standard;
                }
                state = TokenizeState::Keyword;
                last_pos = i;
            }
            TokenizeState::Numeric => 'numeric: {
                if character_is_initial_number(c) {
                    break 'numeric;
                }
                // a digit separator sits between two digits
                if c == b'_' && sql[i - 1].is_ascii_digit() && i + 1 < sql.len() && sql[i + 1].is_ascii_digit() {
                    break 'numeric;
                }
                if character_is_scientific(c) && !character_is_scientific(sql[i - 1]) {
                    if sql[last_pos].is_ascii_digit() {
                        break 'numeric;
                    }
                    if sql[i - 1].is_ascii_digit() {
                        break 'numeric;
                    }
                }
                if (c == b'+' || c == b'-') && character_is_scientific(sql[i - 1]) {
                    break 'numeric;
                }
                // the end of the number: back up to its last digit or dot
                while !character_is_initial_number(sql[i - 1]) {
                    i -= 1;
                }
                behavior.push_token(last_pos, i, TokenType::NumberLiteral, false)?;
                state = TokenizeState::Standard;
                last_pos = i;
                // the byte at `i` is tokenized again in the standard state
                continue 'bytes;
            }
            TokenizeState::Operator => {
                let ends = (c == b'-' && i + 1 < sql.len() && sql[i + 1] == b'-')
                    || (c == b'/' && i + 1 < sql.len() && sql[i + 1] == b'*')
                    || !character_is_operator(c);
                if ends {
                    push_operator_token(behavior, last_pos, i)?;
                    state = TokenizeState::Standard;
                    last_pos = i;
                    continue 'bytes;
                }
            }
            TokenizeState::Keyword => {
                // '$' continues an identifier, as in PostgreSQL
                if c != b'$' && !character_is_keyword(c) {
                    let word = &sql_text[last_pos..i];
                    let ty = if keyword_helper.is_keyword(word) {
                        TokenType::Keyword
                    } else {
                        TokenType::Identifier
                    };
                    behavior.push_token(last_pos, i, ty, false)?;
                    state = TokenizeState::Standard;
                    last_pos = i;
                    continue 'bytes;
                }
            }
            TokenizeState::StringLiteral => {
                i = skip_tokenizer_bytes(sql, i, b'\'', b'\\');
                c = sql[i];
                if c == b'\\' && i + 1 < sql.len() && escape_string {
                    i += 1;
                } else if c == b'\'' {
                    if i + 1 < sql.len() && sql[i + 1] == b'\'' {
                        // an escaped quote
                        i += 1;
                    } else {
                        behavior.push_token(last_pos, i + 1, TokenType::StringLiteral, false)?;
                        last_pos = i + 1;
                        escape_string = false;
                        state = TokenizeState::Standard;
                    }
                }
            }
            TokenizeState::QuotedIdentifier => {
                i = skip_tokenizer_bytes(sql, i, quoted_identifier_delimiter, quoted_identifier_delimiter);
                c = sql[i];
                if c == quoted_identifier_delimiter {
                    if i + 1 < sql.len() && sql[i + 1] == quoted_identifier_delimiter {
                        i += 1;
                    } else {
                        behavior.push_token(last_pos, i + 1, TokenType::Identifier, false)?;
                        last_pos = i + 1;
                        state = TokenizeState::Standard;
                    }
                }
            }
            TokenizeState::SingleLineComment => {
                i = skip_tokenizer_bytes(sql, i, b'\n', b'\r');
                c = sql[i];
                if c == b'\n' || c == b'\r' {
                    behavior.push_token(last_pos, i + 1, TokenType::Comment, false)?;
                    last_pos = i + 1;
                    state = TokenizeState::Standard;
                }
            }
            TokenizeState::MultiLineComment => {
                i = skip_tokenizer_bytes(sql, i, b'/', b'*');
                c = sql[i];
                if c == b'/' && i + 1 < sql.len() && sql[i + 1] == b'*' {
                    i += 1;
                    multi_line_comment_depth += 1;
                } else if c == b'*' && i + 1 < sql.len() && sql[i + 1] == b'/' {
                    i += 1;
                    multi_line_comment_depth -= 1;
                    if multi_line_comment_depth == 0 {
                        behavior.push_token(last_pos, i + 1, TokenType::Comment, false)?;
                        last_pos = i + 1;
                        state = TokenizeState::Standard;
                    }
                }
            }
            TokenizeState::DollarQuotedString => 'dollar: {
                i = skip_tokenizer_bytes(sql, i, b'$', b'$');
                c = sql[i];
                if c != b'$' || i + 1 >= sql.len() {
                    break 'dollar;
                }
                let start = i + 1;
                let mut end = start;
                while end < sql.len() && sql[end] != b'$' {
                    end += 1;
                }
                if end >= sql.len() || end - start != dollar_quote_marker.len() || &sql[start..end] != dollar_quote_marker
                {
                    break 'dollar;
                }
                behavior.push_token(last_pos, end + 1, TokenType::StringLiteral, false)?;
                dollar_quote_marker = &[];
                state = TokenizeState::Standard;
                i = end;
                last_pos = i + 1;
            }
        }
        i += 1;
    }
    match state {
        TokenizeState::SingleLineComment => {
            behavior.push_token(last_pos, sql.len(), TokenType::Comment, false)?;
            return Ok(false);
        }
        TokenizeState::MultiLineComment => {
            behavior.push_token(last_pos, sql.len(), TokenType::Comment, true)?;
            return Ok(false);
        }
        TokenizeState::Operator => {
            push_operator_token(behavior, last_pos, sql.len())?;
            return Ok(true);
        }
        TokenizeState::DollarQuotedString => {
            behavior.push_token(last_pos, sql.len(), TokenType::StringLiteral, true)?;
            return Ok(false);
        }
        _ => {}
    }
    // HandleLastToken
    let last_word = if last_pos <= sql.len() {
        behavior.substring(last_pos, sql.len())
    } else {
        String::new()
    };
    behavior.on_last_token(keyword_helper, state, last_word, last_pos)?;
    Ok(true)
}
