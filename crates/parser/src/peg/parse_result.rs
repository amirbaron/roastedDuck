//! The parse tree the matcher builds for the transformer (DuckDB's `ParseResult`
//! hierarchy, `src/include/duckdb/parser/peg/transformer/parse_result.hpp`).
//!
//! Results live in a [`ParseResultArena`]: the packrat cache hands the same result to every
//! matcher that asks for a memoized rule at the same position.

use std::borrow::Cow;
use std::num::NonZeroUsize;

use roastedduck_common::{Error, Result};

use super::arena::Arena;
use super::compiled_grammar::RuleId;

/// A shared parse result.
pub type ParseResultRef<'a> = &'a ParseResult<'a>;

/// The results of one statement, their lists of children and the texts that differ from the query.
#[derive(Debug, Default)]
pub struct ParseResultArena<'a> {
    results: Arena<ParseResult<'a>>,
    children: Arena<ParseResultRef<'a>>,
    texts: Arena<Box<str>>,
}

impl<'a> ParseResultArena<'a> {
    pub fn alloc(&'a self, result: ParseResult<'a>) -> ParseResultRef<'a> {
        if result.is_nothing() {
            return &NOTHING;
        }
        self.results.alloc(result)
    }

    pub fn alloc_children(&'a self, children: &[ParseResultRef<'a>]) -> &'a [ParseResultRef<'a>] {
        self.children.alloc_all(children.iter().copied())
    }

    pub fn alloc_text(&'a self, text: Cow<'a, str>) -> &'a str {
        match text {
            Cow::Borrowed(text) => text,
            Cow::Owned(text) => self.texts.alloc(text.into_boxed_str()),
        }
    }
}

/// The prefix kind of a string literal (DuckDB's `SpecialStringCharacter`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpecialStringCharacter {
    Standard,
    NationalString,
    HexadecimalString,
    EscapeString,
    BitString,
}

/// `GetSpecialStringInfo`: the prefix kind of a string literal token and the length of
/// its prefix including the opening quote.
pub fn special_string_info(text: &str) -> (SpecialStringCharacter, usize) {
    let bytes = text.as_bytes();
    let Some(first) = bytes.first() else {
        return (SpecialStringCharacter::Standard, 0);
    };
    if *first == b'\'' {
        return (SpecialStringCharacter::Standard, 1);
    }
    if bytes.len() > 1 && bytes[1] == b'\'' {
        return match first {
            b'N' | b'n' => (SpecialStringCharacter::NationalString, 2),
            b'X' | b'x' => (SpecialStringCharacter::HexadecimalString, 2),
            b'B' | b'b' => (SpecialStringCharacter::BitString, 2),
            b'E' | b'e' => (SpecialStringCharacter::EscapeString, 2),
            _ => (SpecialStringCharacter::Standard, 1),
        };
    }
    (SpecialStringCharacter::Standard, 1)
}

/// The kind of a parse result (DuckDB's `ParseResultType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseResultType {
    List,
    Optional,
    Repeat,
    Choice,
    Identifier,
    Keyword,
    Operator,
    Number,
    String,
    EndOfInput,
}

impl ParseResultType {
    /// `ParseResultToString`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::List => "LIST",
            Self::Optional => "OPTIONAL",
            Self::Repeat => "REPEAT",
            Self::Choice => "CHOICE",
            Self::Identifier => "IDENTIFIER",
            Self::Keyword => "KEYWORD",
            Self::Operator => "OPERATOR",
            Self::Number => "NUMBER",
            Self::String => "STRING",
            Self::EndOfInput => "END_OF_INPUT",
        }
    }
}

/// The contents of a parse result (the `ParseResult` subclasses).
#[derive(Debug)]
pub enum ParseResultKind<'a> {
    /// `ListParseResult`: the results of a sequence.
    List(&'a [ParseResultRef<'a>]),
    /// `OptionalParseResult`: the result of an optional element, if it matched.
    Optional(Option<ParseResultRef<'a>>),
    /// `RepeatParseResult`: every repetition.
    Repeat(&'a [ParseResultRef<'a>]),
    /// `ChoiceParseResult`: the alternative that matched and its position.
    Choice {
        result: ParseResultRef<'a>,
        selected: usize,
    },
    /// `IdentifierParseResult`: the identifier, unquoted and folded.
    Identifier(&'a str),
    /// `KeywordParseResult`: the keyword as written.
    Keyword(&'a str),
    /// `OperatorParseResult`.
    Operator(&'a str),
    /// `NumberParseResult`: the number as written.
    Number(&'a str),
    /// `StringLiteralParseResult`: the contents between the quotes and the prefix kind.
    String {
        text: &'a str,
        string_type: SpecialStringCharacter,
    },
    /// `EndOfInputParseResult`.
    EndOfInput,
}

/// An offset or a length, stored so that an `Option` of it takes no extra space.
#[derive(Clone, Copy, Debug)]
struct Position(NonZeroUsize);

impl Position {
    const fn new(value: usize) -> Option<Self> {
        match NonZeroUsize::new(!value) {
            Some(inverted) => Some(Self(inverted)),
            None => None,
        }
    }

    const fn get(self) -> usize {
        !self.0.get()
    }
}

/// One node of the parse tree (DuckDB's `ParseResult`). A large statement has millions of them,
/// so they are kept small.
#[derive(Debug)]
pub struct ParseResult<'a> {
    /// The rule that produced the result; the transformer runs that rule's transform.
    pub rule: Option<RuleId>,
    /// The name of the rule or matcher that produced the result (empty if none).
    pub name: &'static str,
    offset: Option<Position>,
    length: Option<Position>,
    pub kind: ParseResultKind<'a>,
}

/// The depth of the parse tree under `root` (a leaf is 1), counted without recursion; the
/// count stops at `limit + 1`.
pub fn tree_depth(root: ParseResultRef<'_>, limit: usize) -> usize {
    let mut deepest = 0;
    let mut pending: Vec<(ParseResultRef<'_>, usize)> = vec![(root, 1)];
    while let Some((node, depth)) = pending.pop() {
        deepest = deepest.max(depth);
        if deepest > limit {
            return deepest;
        }
        match &node.kind {
            ParseResultKind::List(children) | ParseResultKind::Repeat(children) => {
                pending.extend(children.iter().map(|child| (*child, depth + 1)));
            }
            ParseResultKind::Optional(Some(child)) | ParseResultKind::Choice { result: child, .. } => {
                pending.push((child, depth + 1));
            }
            _ => {}
        }
    }
    deepest
}

/// The result of every unnamed optional element that did not match. Each expression has more than
/// ten of them, which would otherwise be most of the results.
static NOTHING: ParseResult<'static> = ParseResult::new(ParseResultKind::Optional(None), None, None);

impl<'a> ParseResult<'a> {
    /// Whether the result is equal to [`NOTHING`].
    const fn is_nothing(&self) -> bool {
        matches!(self.kind, ParseResultKind::Optional(None))
            && self.rule.is_none()
            && self.offset.is_none()
            && self.length.is_none()
            && self.name.is_empty()
    }

    pub const fn new(kind: ParseResultKind<'a>, offset: Option<usize>, length: Option<usize>) -> Self {
        Self {
            rule: None,
            name: "",
            offset: match offset {
                Some(offset) => Position::new(offset),
                None => None,
            },
            length: match length {
                Some(length) => Position::new(length),
                None => None,
            },
            kind,
        }
    }

    /// Where the result starts in the query.
    pub fn offset(&self) -> Option<usize> {
        self.offset.map(Position::get)
    }

    /// The extent of the result: a token's length, or the enclosing extent of children.
    pub fn length(&self) -> Option<usize> {
        self.length.map(Position::get)
    }

    /// A composite result whose extent encloses its children's (`EncloseChild`).
    pub fn composite(kind: ParseResultKind<'a>, offset: Option<usize>) -> Self {
        let mut result = Self::new(kind, offset, None);
        if let Some(start) = offset {
            let mut end: Option<usize> = None;
            let mut enclose = |child: &Self| {
                if let Some(child_offset) = child.offset() {
                    let child_end = child_offset + child.length().unwrap_or(0);
                    end = Some(end.map_or(child_end, |end| end.max(child_end)).max(start));
                }
            };
            match &result.kind {
                ParseResultKind::List(children) | ParseResultKind::Repeat(children) => {
                    for child in *children {
                        enclose(child);
                    }
                }
                ParseResultKind::Optional(Some(child)) | ParseResultKind::Choice { result: child, .. } => {
                    enclose(child);
                }
                _ => {}
            }
            result.length = end.and_then(|end| Position::new(end - start));
        }
        result
    }

    pub const fn result_type(&self) -> ParseResultType {
        match &self.kind {
            ParseResultKind::List(_) => ParseResultType::List,
            ParseResultKind::Optional(_) => ParseResultType::Optional,
            ParseResultKind::Repeat(_) => ParseResultType::Repeat,
            ParseResultKind::Choice { .. } => ParseResultType::Choice,
            ParseResultKind::Identifier(_) => ParseResultType::Identifier,
            ParseResultKind::Keyword(_) => ParseResultType::Keyword,
            ParseResultKind::Operator(_) => ParseResultType::Operator,
            ParseResultKind::Number(_) => ParseResultType::Number,
            ParseResultKind::String { .. } => ParseResultType::String,
            ParseResultKind::EndOfInput => ParseResultType::EndOfInput,
        }
    }

    /// The error of a `Cast` to the wrong kind.
    fn cast_error(&self, expected: ParseResultType) -> Error {
        Error::internal(format!(
            "Failed to cast parse result of type {} to type {} for rule {}",
            expected.name(),
            self.result_type().name(),
            self.name
        ))
    }

    /// `Cast<ListParseResult>`.
    pub fn list(&self) -> Result<List<'_>> {
        match &self.kind {
            ParseResultKind::List(children) => Ok(List { children }),
            _ => Err(self.cast_error(ParseResultType::List)),
        }
    }

    /// `Cast<OptionalParseResult>().optional_result`.
    pub fn optional(&self) -> Result<Option<&Self>> {
        match &self.kind {
            ParseResultKind::Optional(result) => Ok(*result),
            _ => Err(self.cast_error(ParseResultType::Optional)),
        }
    }

    /// `Cast<RepeatParseResult>().children`.
    pub fn repeat(&self) -> Result<&[ParseResultRef<'a>]> {
        match &self.kind {
            ParseResultKind::Repeat(children) => Ok(children),
            _ => Err(self.cast_error(ParseResultType::Repeat)),
        }
    }

    /// `Cast<ChoiceParseResult>()`: the alternative that matched.
    pub fn choice(&self) -> Result<&Self> {
        self.choice_with_index().map(|(result, _)| result)
    }

    /// `Cast<ChoiceParseResult>()`: the alternative that matched and its position.
    pub fn choice_with_index(&self) -> Result<(&Self, usize)> {
        match &self.kind {
            ParseResultKind::Choice { result, selected } => Ok((result, *selected)),
            _ => Err(self.cast_error(ParseResultType::Choice)),
        }
    }

    /// `Cast<IdentifierParseResult>().identifier`.
    pub fn identifier(&self) -> Result<&str> {
        match &self.kind {
            ParseResultKind::Identifier(identifier) => Ok(identifier),
            _ => Err(self.cast_error(ParseResultType::Identifier)),
        }
    }

    /// `Cast<KeywordParseResult>().keyword`.
    pub fn keyword(&self) -> Result<&str> {
        match &self.kind {
            ParseResultKind::Keyword(keyword) => Ok(keyword),
            _ => Err(self.cast_error(ParseResultType::Keyword)),
        }
    }

    /// The keyword of a keyword result, or of a rule that matched a keyword (2.0 grammars
    /// spell many keyword alternatives as rules of their own, `RowsFraming <- 'ROWS'`):
    /// the first keyword the result holds.
    pub fn keyword_text(&self) -> Result<&str> {
        match &self.kind {
            ParseResultKind::Keyword(keyword) => Ok(keyword),
            ParseResultKind::Choice { result, .. } => result.keyword_text(),
            ParseResultKind::List(children) => children
                .iter()
                .find_map(|child| child.keyword_text().ok())
                .ok_or_else(|| self.cast_error(ParseResultType::Keyword)),
            _ => Err(self.cast_error(ParseResultType::Keyword)),
        }
    }

    /// `Cast<OperatorParseResult>().operator_token`.
    pub fn operator(&self) -> Result<&str> {
        match &self.kind {
            ParseResultKind::Operator(token) => Ok(token),
            _ => Err(self.cast_error(ParseResultType::Operator)),
        }
    }

    /// `Cast<NumberParseResult>().number`.
    pub fn number(&self) -> Result<&str> {
        match &self.kind {
            ParseResultKind::Number(number) => Ok(number),
            _ => Err(self.cast_error(ParseResultType::Number)),
        }
    }

    /// `Cast<StringLiteralParseResult>()`: the string and its prefix kind.
    pub fn string_literal(&self) -> Result<(&str, SpecialStringCharacter)> {
        match &self.kind {
            ParseResultKind::String { text, string_type } => Ok((text, *string_type)),
            _ => Err(self.cast_error(ParseResultType::String)),
        }
    }

    /// `ExtractResultFromParens`: `D` of `Parens(D) <- '(' D ')'`.
    pub fn parens_content(&self) -> Result<ParseResultRef<'_>> {
        self.list()?.child(1)
    }

    /// `ExtractParseResultsFromList`: the elements of `List(D) <- D (',' D)* ','?`.
    pub fn list_elements(&self) -> Result<Vec<ParseResultRef<'_>>> {
        let list = self.list()?;
        let mut result = vec![list.child(0)?];
        if let Some(repeat) = list.optional(1)? {
            for child in repeat.repeat()? {
                result.push(child.list()?.child(1)?);
            }
        }
        Ok(result)
    }

    /// `GetLocation`: the offset and the length (0 when unknown).
    pub fn location(&self) -> Option<(usize, usize)> {
        self.offset().map(|offset| (offset, self.length().unwrap_or(0)))
    }
}

/// A list parse result (DuckDB's `ListParseResult`), with accessors for its children.
#[derive(Clone, Copy, Debug)]
pub struct List<'a> {
    pub children: &'a [ParseResultRef<'a>],
}

impl<'a> List<'a> {
    /// `GetChild`.
    pub fn child(&self, index: usize) -> Result<ParseResultRef<'a>> {
        self.children
            .get(index)
            .copied()
            .ok_or_else(|| Error::internal("Child index out of bounds"))
    }

    pub const fn len(&self) -> usize {
        self.children.len()
    }

    pub const fn is_empty(&self) -> bool {
        self.children.is_empty()
    }

    /// `Child<ListParseResult>`.
    pub fn list(&self, index: usize) -> Result<List<'a>> {
        self.child(index)?.list()
    }

    /// `Child<OptionalParseResult>(index).optional_result`.
    pub fn optional(&self, index: usize) -> Result<Option<ParseResultRef<'a>>> {
        self.child(index)?.optional()
    }

    /// `Child<ChoiceParseResult>(index).result`.
    pub fn choice(&self, index: usize) -> Result<ParseResultRef<'a>> {
        self.child(index)?.choice()
    }

    /// `Child<RepeatParseResult>(index).children`.
    pub fn repeat(&self, index: usize) -> Result<&'a [ParseResultRef<'a>]> {
        self.child(index)?.repeat()
    }

    /// `Child<IdentifierParseResult>(index).identifier`.
    pub fn identifier(&self, index: usize) -> Result<&'a str> {
        self.child(index)?.identifier()
    }

    /// `Child<KeywordParseResult>(index).keyword`.
    pub fn keyword(&self, index: usize) -> Result<&'a str> {
        self.child(index)?.keyword()
    }

    /// Whether the optional child `index` matched (`HasResult`).
    pub fn has(&self, index: usize) -> Result<bool> {
        Ok(self.optional(index)?.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_is_small() {
        assert_eq!(size_of::<ParseResult<'_>>(), 64);
    }

    #[test]
    fn a_result_keeps_its_place() {
        for place in [None, Some(0), Some(7), Some(usize::MAX - 1)] {
            let result = ParseResult::new(ParseResultKind::EndOfInput, place, place);
            assert_eq!((result.offset(), result.length()), (place, place));
        }
    }
}
