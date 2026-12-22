//! The grammar matchers (DuckDB's `Matcher` hierarchy, `src/include/duckdb/parser/peg/matcher/`,
//! with `MatcherFactory` of `matcher_factory.cpp` and the FIRST sets of
//! `matcher_first_set.cpp`).
//!
//! Every named rule becomes a list matcher whose children are the rule's expression;
//! sequences are lists, choices, `?`, `+` and `*` their structural matchers, and literals
//! keyword matchers. A few rules are terminal: identifiers, literals and operators are
//! matched by dedicated atomic matchers (`BuildTerminalRuleOverrides`). DuckDB allocates the
//! matchers in a `MatcherAllocator` and links them by reference; here they live in one
//! arena and refer to each other by [`MatcherId`].

use std::borrow::Cow;
use std::collections::HashMap;

use roastedduck_common::{Error, Result};

use super::compiled_grammar::RuleId;
use super::keyword_helper::{KeywordHelper, identifier_mask};
use super::literal_table::{KeywordCategories, LiteralInfo};
use super::parse_result::{
    ParseResult, ParseResultArena, ParseResultKind, ParseResultRef, special_string_info,
};
use super::parsed_grammar::ParsedGrammar;
use super::peg_parser::{PegExpression, PegExpressionType};
use super::tokenizer::{
    MatcherToken, TokenType, character_is_initial_number, character_is_keyword, character_is_number,
    character_is_operator, character_is_scientific, token_class,
};

/// What a suggestion stands for (DuckDB's `SuggestionState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SuggestionState {
    Keyword,
    CatalogName,
    SchemaName,
    TableName,
    TypeName,
    ColumnName,
    FileName,
    Directory,
    Variable,
    ScalarFunctionName,
    TableFunctionName,
    PragmaName,
    SettingName,
    ReservedVariable,
    BareLabel,
}

/// How a candidate is written out (DuckDB's `CandidateType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CandidateType {
    /// Keywords take the case of the typed prefix.
    Keyword,
    /// Identifiers are quoted where needed.
    Identifier,
    /// Literals are written as they are.
    Literal,
}

/// A possible completion before scoring (DuckDB's `AutoCompleteCandidate`).
#[derive(Clone, Debug)]
pub struct AutoCompleteCandidate {
    pub candidate: String,
    pub suggestion_type: SuggestionState,
    /// The higher the bonus, the better the candidate ranks.
    pub score_bonus: i32,
    pub candidate_type: CandidateType,
    /// A character appended to the suggestion (`'\0'` in DuckDB when there is none).
    pub extra_char: Option<char>,
    /// The byte offset in the query the suggestion replaces from.
    pub suggestion_pos: usize,
    /// The final score.
    pub score: Option<usize>,
}

impl AutoCompleteCandidate {
    pub fn new(
        candidate: impl Into<String>,
        suggestion_type: SuggestionState,
        score_bonus: i32,
        candidate_type: CandidateType,
    ) -> Self {
        Self {
            candidate: candidate.into(),
            suggestion_type,
            score_bonus,
            candidate_type,
            extra_char: None,
            suggestion_pos: 0,
            score: None,
        }
    }
}

/// What the matcher found could come next (DuckDB's `MatcherSuggestion`).
#[derive(Clone, Debug)]
pub struct MatcherSuggestion {
    /// The literal suggestion (empty for catalog-filled suggestions).
    pub keyword: AutoCompleteCandidate,
    pub ty: SuggestionState,
    pub extra_char: Option<char>,
}

impl MatcherSuggestion {
    pub fn keyword(candidate: AutoCompleteCandidate) -> Self {
        let ty = candidate.suggestion_type;
        Self {
            keyword: candidate,
            ty,
            extra_char: None,
        }
    }

    pub fn entries(ty: SuggestionState) -> Self {
        Self {
            keyword: AutoCompleteCandidate::new("", ty, 0, CandidateType::Identifier),
            ty,
            extra_char: None,
        }
    }
}

/// Whether a suggestion must be satisfied before what follows it (DuckDB's
/// `SuggestionType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuggestionType {
    Optional,
    Mandatory,
}

/// The score bonus and appended character of a keyword suggestion (DuckDB's `KeywordInfo`).
#[derive(Clone, Copy, Debug)]
pub struct KeywordInfo {
    pub score_bonus: i32,
    pub extra_char: Option<char>,
}

/// The index of a matcher in its grammar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MatcherId(pub u32);

impl MatcherId {
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Which operators an operator matcher accepts (DuckDB's `OperatorMatcherMode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperatorMatcherMode {
    /// Operators without a precedence level of their own (`OperatorLiteral`).
    GenericPrecedence,
    /// Every operator (`AnyOperatorLiteral`).
    AllOperators,
}

/// The kinds of matchers (DuckDB's `Matcher` subclasses).
#[derive(Clone, Debug)]
pub enum MatcherKind {
    /// `KeywordMatcher`: one token, compared case-insensitively through its literal.
    Keyword {
        keyword: String,
        info: KeywordInfo,
        literal: LiteralInfo,
    },
    /// `ListMatcher`: a sequence.
    List {
        matchers: Vec<MatcherId>,
        suppress_suggestions: bool,
    },
    /// `ChoiceMatcher`: the first alternative that matches. A choice of keywords
    /// dispatches on the current token's literal (`LiteralChoiceMatcher`).
    Choice {
        matchers: Vec<MatcherId>,
        literal_children: Option<Vec<(u16, usize)>>,
    },
    /// `OptionalMatcher`.
    Optional(MatcherId),
    /// `RepeatMatcher`: one or more.
    Repeat(MatcherId),
    /// `IdentifierMatcher` (`reserved: false`), which accepts the keywords of its
    /// category mask, and `ReservedIdentifierMatcher` (`reserved: true`), which accepts all.
    Identifier {
        suggestion_type: SuggestionState,
        reserved: bool,
        mask: KeywordCategories,
    },
    /// `StringLiteralMatcher`.
    StringLiteral,
    /// `NumberLiteralMatcher`.
    NumberLiteral,
    /// `OperatorMatcher`.
    Operator(OperatorMatcherMode),
    /// `DottedNameMatcher`.
    DottedName,
    /// `EndOfInputMatcher`.
    EndOfInput,
}

/// The tokens a matcher can start with (DuckDB's `MatcherFirstSet`).
#[derive(Clone, Debug, Default)]
pub struct FirstSet {
    pub computed: bool,
    /// The matcher can succeed without consuming a token.
    pub nullable: bool,
    /// No information: never skip.
    pub any: bool,
    /// `MatcherTokenClass` bits.
    pub class_mask: u8,
    /// A bit set over literal ids.
    pub literals: Vec<u64>,
}

impl FirstSet {
    fn has_literal(&self, literal_id: u16) -> bool {
        let word = usize::from(literal_id) / 64;
        word < self.literals.len() && (self.literals[word] >> (literal_id % 64)) & 1 != 0
    }

    fn add_literal(&mut self, literal_id: u16) {
        let word = usize::from(literal_id) / 64;
        if word >= self.literals.len() {
            self.literals.resize(word + 1, 0);
        }
        self.literals[word] |= 1 << (literal_id % 64);
    }

    /// `Merge`: whether anything changed.
    fn merge(&mut self, other: &Self) -> bool {
        let mut changed = false;
        if other.any && !self.any {
            self.any = true;
            changed = true;
        }
        if self.class_mask | other.class_mask != self.class_mask {
            self.class_mask |= other.class_mask;
            changed = true;
        }
        if other.literals.len() > self.literals.len() {
            self.literals.resize(other.literals.len(), 0);
        }
        for (mine, theirs) in self.literals.iter_mut().zip(&other.literals) {
            let merged = *mine | theirs;
            if merged != *mine {
                *mine = merged;
                changed = true;
            }
        }
        changed
    }

    /// `MightMatch`: false only if the matcher certainly cannot match `token`.
    pub fn might_match(&self, token: Option<&MatcherToken>) -> bool {
        if !self.computed || self.any || self.nullable {
            return true;
        }
        let Some(token) = token else {
            return false;
        };
        if token.token_class & self.class_mask != 0 {
            return true;
        }
        let literal_id = token.literal.literal_id;
        literal_id != 0 && self.has_literal(literal_id)
    }
}

/// One matcher.
#[derive(Clone, Debug)]
pub struct Matcher {
    pub kind: MatcherKind,
    /// The name of the rule the matcher was created for, or of the terminal matcher.
    pub name: &'static str,
    pub rule: Option<RuleId>,
    pub packrat_memoized: bool,
    pub collapsible: bool,
    /// Built by the factory with its type's semantics (lists, choices, optionals, repeats).
    pub structural: bool,
    pub first_set: FirstSet,
}

impl Matcher {
    const fn new(kind: MatcherKind) -> Self {
        Self {
            kind,
            name: "",
            rule: None,
            packrat_memoized: false,
            collapsible: false,
            structural: false,
            first_set: FirstSet {
                computed: false,
                nullable: false,
                any: false,
                class_mask: 0,
                literals: Vec::new(),
            },
        }
    }

    /// `IsAtomic`.
    pub const fn is_atomic(&self) -> bool {
        !matches!(
            self.kind,
            MatcherKind::List { .. } | MatcherKind::Choice { .. } | MatcherKind::Optional(_) | MatcherKind::Repeat(_)
        )
    }
}

/// `OperatorMatcher::HasSpecialPrecedence`: operators with a precedence level of their own.
pub fn operator_has_special_precedence(operator: &str) -> bool {
    match operator.len() {
        1 => matches!(operator.as_bytes()[0], b'=' | b'<' | b'>' | b'~'),
        2 => matches!(operator, "->" | "<=" | ">=" | "!=" | "==" | "<>" | "~~" | "~*" | "!~"),
        3 => matches!(operator, "~~*" | "~~~" | "!~~" | "!~*"),
        4 => operator == "!~~*",
        _ => false,
    }
}

/// How identifiers are folded (DuckDB's `IdentifierCaseMode`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IdentifierCaseMode {
    #[default]
    PreserveCase,
    Lowercase,
    Uppercase,
}

impl IdentifierCaseMode {
    /// `MatchState::FoldIdentifier`.
    pub fn fold(self, text: Cow<'_, str>) -> Cow<'_, str> {
        match self {
            Self::PreserveCase => text,
            Self::Lowercase => text.to_lowercase().into(),
            Self::Uppercase => text.to_uppercase().into(),
        }
    }
}

/// What an atomic matcher produced (DuckDB's `MatcherResult`).
#[derive(Clone, Copy, Debug)]
pub enum MatcherResult<'a> {
    Failure,
    /// A match, with its parse result when results are built.
    Success(Option<ParseResultRef<'a>>),
}

impl MatcherResult<'_> {
    pub const fn is_success(&self) -> bool {
        matches!(self, Self::Success(_))
    }
}

/// `IdentifierMatcher::IsQuoted`.
fn is_quoted(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 2 && matches!(bytes[0], b'"' | b'`') && bytes[0] == bytes[bytes.len() - 1]
}

/// `IdentifierMatcher::UnquoteIdentifier`.
fn unquote_identifier(text: &str) -> Cow<'_, str> {
    let delimiter = &text[..1];
    unescape(&text[1..text.len() - 1], &delimiter.repeat(2), delimiter)
}

/// `text` with every `doubled` delimiter as one.
fn unescape<'t>(text: &'t str, doubled: &str, delimiter: &str) -> Cow<'t, str> {
    if text.contains(doubled) {
        text.replace(doubled, delimiter).into()
    } else {
        text.into()
    }
}

/// `IdentifierMatcher::IsSingleQuoted`.
fn is_single_quoted(text: &str) -> bool {
    text.starts_with('\'') && text.ends_with('\'')
}

/// `IdentifierMatcher::SupportsStringLiteral`: table and file names can be strings.
const fn supports_string_literal(ty: SuggestionState) -> bool {
    matches!(ty, SuggestionState::TableName | SuggestionState::FileName)
}

/// `IdentifierMatcher::IsIdentifier`.
fn is_identifier(text: &str, ty: SuggestionState) -> bool {
    let Some(first) = text.bytes().next() else {
        return false;
    };
    if is_single_quoted(text) && supports_string_literal(ty) {
        return true;
    }
    if is_quoted(text) {
        return true;
    }
    if character_is_initial_number(first) {
        return false;
    }
    if text.ends_with('\'') {
        // a prefixed string literal such as x'41' or e'ab'
        return false;
    }
    character_is_keyword(first)
}

/// `StringLiteralMatcher::TryGetDollarQuoteDelimiterLength`.
fn dollar_quote_delimiter_length(token: &MatcherToken) -> Option<usize> {
    if token.unterminated || !token.text.starts_with('$') {
        return None;
    }
    let delimiter_end = token.text[1..].find('$')? + 1;
    let delimiter_length = delimiter_end + 1;
    if token.text.len() < delimiter_length * 2 {
        return None;
    }
    let delimiter = &token.text[..delimiter_length];
    token.text.ends_with(delimiter).then_some(delimiter_length)
}

/// `StringLiteralMatcher::IsSingleQuotedStringLiteral`.
fn is_single_quoted_string_literal(token: &MatcherToken, prefix_len: usize) -> bool {
    if prefix_len == 0 {
        return false;
    }
    let bytes = token.text.as_bytes();
    if bytes.len() < prefix_len + 1 {
        return false;
    }
    bytes[prefix_len - 1] == b'\'' && bytes[bytes.len() - 1] == b'\''
}

/// `StringLiteralMatcher::StripStringLiteral`.
fn strip_string_literal(token: &MatcherToken, prefix_len: usize) -> Cow<'_, str> {
    if let Some(delimiter_length) = dollar_quote_delimiter_length(token) {
        return token.text[delimiter_length..token.text.len() - delimiter_length].into();
    }
    unescape(&token.text[prefix_len..token.text.len() - 1], "''", "'")
}

/// `DottedNameMatcher::IsDottedName`: two or more labels separated by single dots, each
/// label words joined by single dashes, each word letters, digits, `_` or non-ASCII bytes.
pub fn is_dotted_name(text: &str) -> bool {
    let mut label_count = 0usize;
    let mut word_length = 0usize;
    let bytes = text.as_bytes();
    for i in 0..=bytes.len() {
        let c = bytes.get(i).copied().unwrap_or(b'.');
        if c == b'.' || c == b'-' {
            if word_length == 0 {
                return false;
            }
            word_length = 0;
            if c == b'.' {
                label_count += 1;
            }
            continue;
        }
        if !c.is_ascii_alphanumeric() && c != b'_' && c < 0x80 {
            return false;
        }
        word_length += 1;
    }
    label_count >= 2
}

/// The state atomic matchers advance (the token cursor of DuckDB's `MatchState`).
#[derive(Debug)]
pub struct AtomicInput<'c, 't> {
    pub tokens: &'t [MatcherToken],
    pub position: usize,
    pub max_token_index: &'c mut usize,
    /// Where the results go, if they are built.
    pub arena: Option<&'t ParseResultArena<'t>>,
    pub case_mode: IdentifierCaseMode,
    /// The token types the match assigns (`TokenIterator::SetPreviousTokenType`), when
    /// they are being collected (`sql_tokenize`).
    pub token_types: Option<&'c mut [TokenType]>,
}

/// `IdentifierMatcher::GetTokenType`: what an identifier matched in a position is.
const fn identifier_token_type(suggestion_type: SuggestionState) -> TokenType {
    match suggestion_type {
        SuggestionState::CatalogName => TokenType::CatalogName,
        SuggestionState::SchemaName => TokenType::SchemaName,
        SuggestionState::TableName => TokenType::TableName,
        SuggestionState::TypeName => TokenType::TypeName,
        SuggestionState::ColumnName => TokenType::ColumnName,
        SuggestionState::ScalarFunctionName => TokenType::ScalarFunction,
        SuggestionState::TableFunctionName => TokenType::TableFunction,
        SuggestionState::PragmaName => TokenType::PragmaFunction,
        SuggestionState::SettingName => TokenType::SettingName,
        _ => TokenType::Identifier,
    }
}

impl AtomicInput<'_, '_> {
    fn current(&self) -> Option<&MatcherToken> {
        self.tokens.get(self.position)
    }

    /// `Advance` and `UpdateMaxTokenIndex`.
    fn advance(&mut self) {
        self.position += 1;
        if self.position > *self.max_token_index {
            *self.max_token_index = self.position;
        }
    }
}

/// A leaf parse result for `matcher`, named after its rule (`AllocateParseResult`).
fn leaf<'t>(
    arena: &'t ParseResultArena<'t>,
    matcher: &Matcher,
    kind: ParseResultKind<'t>,
    token: &MatcherToken,
) -> ParseResultRef<'t> {
    leaf_at(arena, matcher, kind, token.offset, token.length)
}

fn leaf_at<'t>(
    arena: &'t ParseResultArena<'t>,
    matcher: &Matcher,
    kind: ParseResultKind<'t>,
    offset: usize,
    length: usize,
) -> ParseResultRef<'t> {
    let mut result = ParseResult::new(kind, Some(offset), Some(length));
    result.rule = matcher.rule;
    result.name = matcher.name;
    arena.alloc(result)
}

/// `AtomicMatcher::MatchAtomic` of every atomic matcher.
pub fn match_atomic<'t>(matcher: &Matcher, input: &mut AtomicInput<'_, 't>) -> Result<MatcherResult<'t>> {
    let tokens = input.tokens;
    let Some(token) = tokens.get(input.position) else {
        return Ok(MatcherResult::Failure);
    };
    match &matcher.kind {
        MatcherKind::Keyword { keyword, literal, .. } => {
            let matches = if literal.literal_id != 0 {
                token.literal == *literal
            } else {
                keyword.eq_ignore_ascii_case(&token.text)
            };
            if !matches {
                return Ok(MatcherResult::Failure);
            }
            input.advance();
            let Some(arena) = input.arena else {
                return Ok(MatcherResult::Success(None));
            };
            // a keyword result carries the keyword matcher's (empty) name
            let mut result = ParseResult::new(
                ParseResultKind::Keyword(&token.text),
                Some(token.offset),
                Some(token.length),
            );
            result.rule = matcher.rule;
            Ok(MatcherResult::Success(Some(arena.alloc(result))))
        }
        MatcherKind::Identifier {
            suggestion_type,
            reserved,
            mask,
        } => {
            let allowed = *reserved || !token.literal.is_keyword() || token.literal.has_any_flags(*mask);
            if !allowed || !is_identifier(&token.text, *suggestion_type) {
                return Ok(MatcherResult::Failure);
            }
            input.advance();
            let previous = input.position - 1;
            if let Some(types) = input.token_types.as_deref_mut()
                && let Some(ty) = types.get_mut(previous)
            {
                *ty = identifier_token_type(*suggestion_type);
            }
            let Some(arena) = input.arena else {
                return Ok(MatcherResult::Success(None));
            };
            let path_literal = is_single_quoted(&token.text) && supports_string_literal(*suggestion_type);
            let text = if is_quoted(&token.text) {
                unquote_identifier(&token.text)
            } else if path_literal {
                if *reserved {
                    // the reserved rule does not unwrap path literals, it only avoids folding
                    Cow::Borrowed(token.text.as_str())
                } else {
                    // a single-quoted token in a table or file-name position is a path
                    unescape(&token.text[1..token.text.len() - 1], "''", "'")
                }
            } else {
                input.case_mode.fold(Cow::Borrowed(&token.text))
            };
            Ok(MatcherResult::Success(Some(leaf(
                arena,
                matcher,
                ParseResultKind::Identifier(arena.alloc_text(text)),
                token,
            ))))
        }
        MatcherKind::NumberLiteral => {
            let text = token.text.as_bytes();
            if text.is_empty() || !character_is_initial_number(text[0]) {
                return Ok(MatcherResult::Failure);
            }
            // a lone '.' is the dot operator
            if text.len() == 1 && text[0] == b'.' {
                return Ok(MatcherResult::Failure);
            }
            let mut scientific = false;
            let mut has_dot = text[0] == b'.';
            for &c in &text[1..] {
                if c == b'.' {
                    // at most one dot, and none in the exponent
                    if has_dot || scientific {
                        return Ok(MatcherResult::Failure);
                    }
                    has_dot = true;
                }
                if character_is_scientific(c) {
                    if scientific {
                        return Err(Error::parser("Already found scientific notation"));
                    }
                    scientific = true;
                }
                if scientific && (c == b'+' || c == b'-') {
                    continue;
                }
                if !character_is_number(c) {
                    return Ok(MatcherResult::Failure);
                }
            }
            input.advance();
            let Some(arena) = input.arena else {
                return Ok(MatcherResult::Success(None));
            };
            Ok(MatcherResult::Success(Some(leaf(
                arena,
                matcher,
                ParseResultKind::Number(&token.text),
                token,
            ))))
        }
        MatcherKind::StringLiteral => {
            let (string_type, prefix_len) = special_string_info(&token.text);
            let allows_continuation = is_single_quoted_string_literal(token, prefix_len);
            if !allows_continuation && dollar_quote_delimiter_length(token).is_none() {
                return Ok(MatcherResult::Failure);
            }
            input.advance();
            let mut stripped = if input.arena.is_some() {
                strip_string_literal(token, prefix_len)
            } else {
                Cow::default()
            };
            let mut end_offset = token.offset + token.length;
            if allows_continuation {
                // 'a'\n'b' is 'ab': a standard string literal on a new line continues it
                while let Some(next) = input.current() {
                    if !next.preceded_by_newline || next.preceded_by_block_comment || next.ty != TokenType::StringLiteral
                    {
                        break;
                    }
                    let (next_type, next_prefix) = special_string_info(&next.text);
                    if next_type != super::parse_result::SpecialStringCharacter::Standard
                        || !is_single_quoted_string_literal(next, next_prefix)
                    {
                        break;
                    }
                    if input.arena.is_some() {
                        stripped.to_mut().push_str(&strip_string_literal(next, next_prefix));
                    }
                    end_offset = next.offset + next.length;
                    input.advance();
                }
            }
            let Some(arena) = input.arena else {
                return Ok(MatcherResult::Success(None));
            };
            Ok(MatcherResult::Success(Some(leaf_at(
                arena,
                matcher,
                ParseResultKind::String {
                    text: arena.alloc_text(stripped),
                    string_type,
                },
                token.offset,
                end_offset - token.offset,
            ))))
        }
        MatcherKind::Operator(mode) => {
            if *mode == OperatorMatcherMode::GenericPrecedence && operator_has_special_precedence(&token.text) {
                return Ok(MatcherResult::Failure);
            }
            if !token.text.bytes().all(character_is_operator) {
                return Ok(MatcherResult::Failure);
            }
            input.advance();
            let Some(arena) = input.arena else {
                return Ok(MatcherResult::Success(None));
            };
            Ok(MatcherResult::Success(Some(leaf(
                arena,
                matcher,
                ParseResultKind::Operator(&token.text),
                token,
            ))))
        }
        MatcherKind::DottedName => {
            let start_offset = token.offset;
            let mut text = String::new();
            let mut end_offset = start_offset;
            let mut count = 0usize;
            let mut position = input.position;
            while let Some(next) = input.tokens.get(position) {
                let name_part = !next.text.is_empty()
                    && match next.ty {
                        TokenType::Keyword | TokenType::Identifier | TokenType::NumberLiteral => true,
                        TokenType::Operator => next.text == "." || next.text == "-",
                        _ => false,
                    };
                if next.offset != end_offset || !name_part {
                    break;
                }
                text.push_str(&next.text);
                end_offset = next.offset + next.length;
                position += 1;
                count += 1;
            }
            if count == 0 || !is_dotted_name(&text) {
                return Ok(MatcherResult::Failure);
            }
            input.position = position;
            if input.position > *input.max_token_index {
                *input.max_token_index = input.position;
            }
            let Some(arena) = input.arena else {
                return Ok(MatcherResult::Success(None));
            };
            let text = input.case_mode.fold(text.into());
            Ok(MatcherResult::Success(Some(leaf_at(
                arena,
                matcher,
                ParseResultKind::Identifier(arena.alloc_text(text)),
                start_offset,
                end_offset - start_offset,
            ))))
        }
        MatcherKind::EndOfInput => {
            if token.ty != TokenType::EndOfInput {
                return Ok(MatcherResult::Failure);
            }
            input.advance();
            let Some(arena) = input.arena else {
                return Ok(MatcherResult::Success(None));
            };
            let mut result = ParseResult::new(ParseResultKind::EndOfInput, None, None);
            result.rule = matcher.rule;
            result.name = matcher.name;
            Ok(MatcherResult::Success(Some(arena.alloc(result))))
        }
        MatcherKind::List { .. } | MatcherKind::Choice { .. } | MatcherKind::Optional(_) | MatcherKind::Repeat(_) => {
            Err(Error::internal("match_atomic called on a composite matcher"))
        }
    }
}

/// The atomic matchers' FIRST sets (`InitializeFirstSet`).
fn initialize_atomic_first_set(matcher: &Matcher, first: &mut FirstSet) {
    match &matcher.kind {
        MatcherKind::Keyword { literal, .. } => {
            if literal.literal_id == 0 {
                first.any = true;
            } else {
                first.add_literal(literal.literal_id);
            }
        }
        MatcherKind::Identifier { .. } => first.class_mask = token_class::WORD,
        MatcherKind::NumberLiteral => first.class_mask = token_class::NUMBER,
        MatcherKind::StringLiteral => first.class_mask = token_class::STRING,
        MatcherKind::Operator(mode) => {
            first.class_mask = match mode {
                OperatorMatcherMode::GenericPrecedence => token_class::GENERIC_OPERATOR,
                OperatorMatcherMode::AllOperators => token_class::OPERATOR,
            };
        }
        MatcherKind::DottedName => first.class_mask = token_class::WORD | token_class::NUMBER,
        _ => first.any = true,
    }
}

/// The rules matched by dedicated atomic matchers (`BuildTerminalRuleOverrides`).
fn terminal_rule_override(name: &str, keyword_helper: &KeywordHelper) -> Option<MatcherKind> {
    let identifier = |suggestion_type, reserved| MatcherKind::Identifier {
        suggestion_type,
        reserved,
        mask: identifier_mask(suggestion_type),
    };
    let _ = keyword_helper;
    Some(match name {
        "Identifier" | "IndexName" | "SequenceName" => identifier(SuggestionState::Variable, false),
        "ReservedIdentifier" | "ReservedIndexName" | "ReservedKeyword" | "CopyOptionName" => {
            identifier(SuggestionState::Variable, true)
        }
        "BareColLabel" => identifier(SuggestionState::BareLabel, false),
        "CatalogName" => identifier(SuggestionState::CatalogName, false),
        "SchemaName" => identifier(SuggestionState::SchemaName, false),
        "ReservedSchemaName" => identifier(SuggestionState::SchemaName, true),
        "TableName" => identifier(SuggestionState::TableName, false),
        "ReservedTableName" => identifier(SuggestionState::TableName, true),
        "ColumnName" => identifier(SuggestionState::ColumnName, false),
        "ReservedColumnName" => identifier(SuggestionState::ColumnName, true),
        "FunctionName" => identifier(SuggestionState::ScalarFunctionName, false),
        "ReservedFunctionName" => identifier(SuggestionState::ScalarFunctionName, true),
        "TableFunctionName" => identifier(SuggestionState::TableFunctionName, false),
        "ReservedTableFunctionName" => identifier(SuggestionState::TableFunctionName, true),
        "TypeName" => identifier(SuggestionState::TypeName, false),
        "ReservedTypeName" => identifier(SuggestionState::TypeName, true),
        "PragmaName" => identifier(SuggestionState::PragmaName, false),
        "SettingName" => identifier(SuggestionState::SettingName, false),
        "NumberLiteral" => MatcherKind::NumberLiteral,
        "DottedName" => MatcherKind::DottedName,
        "StringLiteral" => MatcherKind::StringLiteral,
        "OperatorLiteral" => MatcherKind::Operator(OperatorMatcherMode::GenericPrecedence),
        "AnyOperatorLiteral" => MatcherKind::Operator(OperatorMatcherMode::AllOperators),
        "EndOfInput" => MatcherKind::EndOfInput,
        _ => return None,
    })
}

/// The names terminal matchers carry even without a grammar rule of that name.
const fn terminal_matcher_name(kind: &MatcherKind) -> &'static str {
    match kind {
        MatcherKind::NumberLiteral => "NumberLiteral",
        MatcherKind::StringLiteral => "StringLiteral",
        MatcherKind::DottedName => "DottedName",
        _ => "",
    }
}

/// The rules memoized by the packrat cache (the generated `AddPackratMemoizedRule`s).
const PACKRAT_MEMOIZED_RULES: &[&str] = &[
    "Expression",
    "TableRef",
    "ParensTableRef",
    "Identifier",
    "ColId",
    "CatalogQualification",
    "SchemaQualification",
    "ReservedSchemaQualification",
];

/// Rules whose suggestions are suppressed (deprecated `SHOW` forms).
const NO_SUGGESTION_RULES: &[&str] = &["ShowDeprecatedQualifiedTableName", "ShowDeprecatedSelect"];

/// The matchers of a grammar (DuckDB's `MatcherAllocator` with `MatcherFactory`).
#[derive(Debug, Default)]
pub struct Matchers {
    pub matchers: Vec<Matcher>,
}

impl Matchers {
    pub fn get(&self, id: MatcherId) -> &Matcher {
        &self.matchers[id.index()]
    }

    fn allocate(&mut self, matcher: Matcher) -> MatcherId {
        let id = MatcherId(u32::try_from(self.matchers.len()).unwrap_or(u32::MAX));
        self.matchers.push(matcher);
        id
    }
}

/// `MatcherFactory`: builds the matchers of every rule reachable from the root.
pub struct MatcherFactory<'g> {
    grammar: &'g ParsedGrammar,
    keyword_helper: &'g KeywordHelper,
    /// The rule id and interned name of every rule.
    rules: &'g HashMap<String, (RuleId, &'static str)>,
    pub matchers: Matchers,
    /// The matcher of every named rule (lower-case name).
    named: HashMap<String, MatcherId>,
    /// Rules registered but not constructed yet.
    unconstructed: std::collections::HashSet<String>,
    pending: std::collections::VecDeque<String>,
    scheduled: std::collections::HashSet<String>,
    keywords: HashMap<String, MatcherId>,
}

impl std::fmt::Debug for MatcherFactory<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MatcherFactory").finish_non_exhaustive()
    }
}

impl<'g> MatcherFactory<'g> {
    pub fn new(
        grammar: &'g ParsedGrammar,
        keyword_helper: &'g KeywordHelper,
        rules: &'g HashMap<String, (RuleId, &'static str)>,
    ) -> Self {
        Self {
            grammar,
            keyword_helper,
            rules,
            matchers: Matchers::default(),
            named: HashMap::new(),
            unconstructed: std::collections::HashSet::new(),
            pending: std::collections::VecDeque::new(),
            scheduled: std::collections::HashSet::new(),
            keywords: HashMap::new(),
        }
    }

    fn rule_info(&self, name: &str) -> Option<(RuleId, &'static str)> {
        self.rules.get(&name.to_ascii_lowercase()).copied()
    }

    /// `CreateRootMatcher`: the matcher of `root` with everything reachable from it.
    pub fn create_root_matcher(&mut self, root: &str) -> Result<MatcherId> {
        // terminal rule overrides first: they are pre-made and never built from the grammar
        for rule in self.grammar.rules() {
            if let Some(kind) = terminal_rule_override(&rule.name, self.keyword_helper) {
                let mut matcher = Matcher::new(kind);
                matcher.name = terminal_matcher_name(&matcher.kind);
                if let Some((rule_id, name)) = self.rule_info(&rule.name) {
                    matcher.rule = Some(rule_id);
                    matcher.name = name;
                }
                matcher.packrat_memoized = PACKRAT_MEMOIZED_RULES
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(&rule.name));
                let id = self.matchers.allocate(matcher);
                self.named.insert(rule.name.to_ascii_lowercase(), id);
            }
        }
        // EndOfInput is not a grammar rule
        let end_of_input = self.matchers.allocate(Matcher::new(MatcherKind::EndOfInput));
        self.named.insert("endofinput".to_owned(), end_of_input);
        // register every named rule before constructing bodies, so references resolve
        for rule in self.grammar.rules() {
            if !rule.recipe.parameters.is_empty() {
                continue;
            }
            let key = rule.name.to_ascii_lowercase();
            if self.named.contains_key(&key) {
                continue;
            }
            let mut matcher = Matcher::new(MatcherKind::List {
                matchers: Vec::new(),
                suppress_suggestions: false,
            });
            matcher.structural = true;
            let id = self.matchers.allocate(matcher);
            self.named.insert(key.clone(), id);
            self.unconstructed.insert(key);
        }
        self.create_rule_matcher(root, &[])?;
        while let Some(next) = self.pending.pop_front() {
            self.scheduled.remove(&next);
            self.create_rule_matcher(&next, &[])?;
        }
        self.named
            .get(&root.to_ascii_lowercase())
            .copied()
            .ok_or_else(|| Error::internal(format!("Matcher for rule '{root}' has not been built")))
    }

    /// The matcher of the named rule `name` (it must have been built).
    pub fn matcher(&self, name: &str) -> Option<MatcherId> {
        self.named.get(&name.to_ascii_lowercase()).copied()
    }

    fn schedule(&mut self, key: &str) {
        if self.unconstructed.contains(key) && self.scheduled.insert(key.to_owned()) {
            self.pending.push_back(key.to_owned());
        }
    }

    /// `CreateMatcher(rule_name, parameters)`: the matcher of a rule, or of a call of a
    /// parameterized rule (`List(D)`), which always gets a new list.
    fn create_rule_matcher(&mut self, rule_name: &str, parameters: &[MatcherId]) -> Result<MatcherId> {
        let key = rule_name.to_ascii_lowercase();
        let function_call = !parameters.is_empty();
        let id = if function_call {
            let mut matcher = Matcher::new(MatcherKind::List {
                matchers: Vec::new(),
                suppress_suggestions: false,
            });
            matcher.structural = true;
            self.matchers.allocate(matcher)
        } else {
            let Some(id) = self.named.get(&key).copied() else {
                return Err(Error::new(roastedduck_common::ErrorKind::InvalidConfiguration, format!(
                    "Recipe references rule {rule_name}, which doesn't exist in the grammar"
                )));
            };
            if !self.unconstructed.remove(&key) {
                // already constructed (or a terminal override)
                return Ok(id);
            }
            id
        };
        let Some(rule) = self.grammar.rule(rule_name) else {
            return Err(Error::new(roastedduck_common::ErrorKind::InvalidConfiguration, format!(
                "Failed to create matcher for rule {rule_name} - rule is missing"
            )));
        };
        let recipe = rule.recipe.clone();
        if recipe.parameters.len() > 1 {
            return Err(Error::new(roastedduck_common::ErrorKind::InvalidConfiguration, 
                "Only functions with a single parameter are supported",
            ));
        }
        if parameters.len() != recipe.parameters.len() {
            return Err(Error::new(roastedduck_common::ErrorKind::InvalidConfiguration, format!(
                "Parameter count mismatch (rule {rule_name} expected {} parameters but got {})",
                recipe.parameters.len(),
                parameters.len()
            )));
        }
        let expression_matcher = self.create_expression_matcher(&recipe.expression, &recipe, parameters)?;
        let children = if recipe.expression.ty == PegExpressionType::Sequence {
            match &self.matchers.get(expression_matcher).kind {
                MatcherKind::List { matchers, .. } => matchers.clone(),
                _ => vec![expression_matcher],
            }
        } else {
            vec![expression_matcher]
        };
        let Some((rule_id, name)) = self.rule_info(rule_name) else {
            return Err(Error::invalid_input(format!(
                "Failed to compile rule '{rule_name}', no registered data exists for it"
            )));
        };
        let packrat = PACKRAT_MEMOIZED_RULES
            .iter()
            .any(|packrat| packrat.eq_ignore_ascii_case(rule_name));
        let suppress = rule.suppress_suggestions
            || NO_SUGGESTION_RULES
                .iter()
                .any(|rule| rule.eq_ignore_ascii_case(rule_name));
        let collapsible = rule.collapsible;
        let matcher = &mut self.matchers.matchers[id.index()];
        matcher.kind = MatcherKind::List {
            matchers: children,
            suppress_suggestions: suppress,
        };
        matcher.rule = Some(rule_id);
        matcher.name = name;
        matcher.packrat_memoized = packrat;
        matcher.collapsible = collapsible;
        Ok(id)
    }

    /// `CreateMatcher(expression, ...)`.
    fn create_expression_matcher(
        &mut self,
        expression: &PegExpression,
        recipe: &super::peg_parser::PegRule,
        parameters: &[MatcherId],
    ) -> Result<MatcherId> {
        match expression.ty {
            PegExpressionType::Literal => Ok(self.keyword(&expression.text)),
            PegExpressionType::Reference => {
                if let Some(index) = recipe.parameters.get(&expression.text) {
                    return parameters
                        .get(*index)
                        .copied()
                        .ok_or_else(|| Error::internal("missing rule parameter"));
                }
                let key = expression.text.to_ascii_lowercase();
                if let Some(id) = self.named.get(&key).copied() {
                    self.schedule(&key);
                    return Ok(id);
                }
                self.create_rule_matcher(&expression.text, &[])
            }
            PegExpressionType::FunctionCall => {
                if expression.children.len() != 1 {
                    return Err(Error::internal(format!(
                        "Function call '{}' expected a single argument",
                        expression.text
                    )));
                }
                let argument = self.create_expression_matcher(&expression.children[0], recipe, parameters)?;
                self.create_rule_matcher(&expression.text, &[argument])
            }
            PegExpressionType::Sequence | PegExpressionType::Choice => {
                let mut children = Vec::with_capacity(expression.children.len());
                for child in &expression.children {
                    children.push(self.create_expression_matcher(child, recipe, parameters)?);
                }
                if expression.ty == PegExpressionType::Sequence {
                    let mut matcher = Matcher::new(MatcherKind::List {
                        matchers: children,
                        suppress_suggestions: false,
                    });
                    matcher.structural = true;
                    Ok(self.matchers.allocate(matcher))
                } else {
                    Ok(self.choice(children))
                }
            }
            PegExpressionType::Optional | PegExpressionType::Repeat | PegExpressionType::OptionalRepeat => {
                if expression.children.len() != 1 {
                    return Err(Error::internal("PEG postfix expression expected a single child"));
                }
                let child = self.create_expression_matcher(&expression.children[0], recipe, parameters)?;
                let structural = |kind| {
                    let mut matcher = Matcher::new(kind);
                    matcher.structural = true;
                    matcher
                };
                if expression.ty == PegExpressionType::Optional {
                    return Ok(self.matchers.allocate(structural(MatcherKind::Optional(child))));
                }
                let repeat = self.matchers.allocate(structural(MatcherKind::Repeat(child)));
                if expression.ty == PegExpressionType::OptionalRepeat {
                    return Ok(self.matchers.allocate(structural(MatcherKind::Optional(repeat))));
                }
                Ok(repeat)
            }
            PegExpressionType::Regex => Err(Error::internal("REGEX operator not supported in PEG grammar")),
        }
    }

    /// `CreateChoice`: a choice of keywords with distinct literals dispatches on the
    /// current token (`LiteralChoiceMatcher`).
    fn choice(&mut self, children: Vec<MatcherId>) -> MatcherId {
        let mut literal_children = None;
        if children.len() > 1 {
            let mut literals: Vec<(u16, usize)> = Vec::new();
            let mut all_literals = true;
            for (index, child) in children.iter().enumerate() {
                match &self.matchers.get(*child).kind {
                    MatcherKind::Keyword { literal, .. } if literal.literal_id != 0 => {
                        literals.push((literal.literal_id, index));
                    }
                    _ => {
                        all_literals = false;
                        break;
                    }
                }
            }
            if all_literals {
                // the first alternative wins when spellings share an id
                literals.sort_unstable();
                literals.dedup_by_key(|(literal, _)| *literal);
                literal_children = Some(literals);
            }
        }
        let mut matcher = Matcher::new(MatcherKind::Choice {
            matchers: children,
            literal_children,
        });
        matcher.structural = true;
        self.matchers.allocate(matcher)
    }

    /// `Keyword`: one matcher per distinct literal text.
    fn keyword(&mut self, keyword: &str) -> MatcherId {
        if let Some(id) = self.keywords.get(keyword) {
            return *id;
        }
        let info = match keyword {
            "TABLE" => KeywordInfo {
                score_bonus: 1,
                extra_char: Some(' '),
            },
            "." | "(" => KeywordInfo {
                score_bonus: 0,
                extra_char: None,
            },
            _ => KeywordInfo {
                score_bonus: 0,
                extra_char: Some(' '),
            },
        };
        let literal = self.keyword_helper.lookup(keyword);
        let id = self.matchers.allocate(Matcher::new(MatcherKind::Keyword {
            keyword: keyword.to_owned(),
            info,
            literal,
        }));
        self.keywords.insert(keyword.to_owned(), id);
        id
    }
}

/// `ComputeFirstSets`: the FIRST set of every matcher reachable from `root`.
pub fn compute_first_sets(matchers: &mut Matchers, root: MatcherId) {
    let children = |matcher: &Matcher| -> Vec<MatcherId> {
        if !matcher.structural {
            return Vec::new();
        }
        match &matcher.kind {
            MatcherKind::List { matchers, .. } | MatcherKind::Choice { matchers, .. } => matchers.clone(),
            MatcherKind::Optional(child) | MatcherKind::Repeat(child) => vec![*child],
            _ => Vec::new(),
        }
    };
    // the reachable matchers, children before parents (except recursive references)
    let mut order = Vec::new();
    let mut seen = vec![false; matchers.matchers.len()];
    let mut stack: Vec<(MatcherId, bool)> = vec![(root, false)];
    seen[root.index()] = true;
    while let Some((id, expanded)) = stack.pop() {
        if expanded {
            order.push(id);
            continue;
        }
        stack.push((id, true));
        for child in children(matchers.get(id)) {
            if !seen[child.index()] {
                seen[child.index()] = true;
                stack.push((child, false));
            }
        }
    }
    let mut composites = Vec::new();
    for id in &order {
        let matcher = &matchers.matchers[id.index()];
        let mut first = FirstSet::default();
        if matcher.structural {
            composites.push(*id);
        } else {
            initialize_atomic_first_set(matcher, &mut first);
        }
        matchers.matchers[id.index()].first_set = first;
    }
    // least fixed point: the grammar is recursive
    let mut changed = true;
    while changed {
        changed = false;
        for id in &composites {
            let mut first = matchers.get(*id).first_set.clone();
            let nullable = match &matchers.get(*id).kind {
                MatcherKind::List { matchers: list, .. } => {
                    let mut all_nullable = true;
                    for child in list {
                        let child_first = &matchers.get(*child).first_set;
                        changed |= first.merge(child_first);
                        if !child_first.nullable {
                            all_nullable = false;
                            break;
                        }
                    }
                    all_nullable
                }
                MatcherKind::Choice { matchers: list, .. } => {
                    let mut any_nullable = false;
                    for child in list {
                        let child_first = &matchers.get(*child).first_set;
                        changed |= first.merge(child_first);
                        any_nullable = any_nullable || child_first.nullable;
                    }
                    any_nullable
                }
                MatcherKind::Optional(child) => {
                    changed |= first.merge(&matchers.get(*child).first_set);
                    true
                }
                MatcherKind::Repeat(child) => {
                    let child_first = &matchers.get(*child).first_set;
                    changed |= first.merge(child_first);
                    child_first.nullable
                }
                _ => continue,
            };
            if nullable && !first.nullable {
                first.nullable = true;
                changed = true;
            }
            matchers.matchers[id.index()].first_set = first;
        }
    }
    for id in order {
        matchers.matchers[id.index()].first_set.computed = true;
    }
}
