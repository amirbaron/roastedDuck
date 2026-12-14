//! The parse tree the matcher builds for the transformer (DuckDB's `ParseResult`
//! hierarchy, `src/include/duckdb/parser/peg/transformer/parse_result.hpp`).
//!
//! Results are reference counted: the packrat cache hands the same result to every
//! matcher that asks for a memoized rule at the same position, as DuckDB's arena does.

use std::cell::Cell;
use std::rc::Rc;

use roastedduck_common::{Error, Result};

use super::compiled_grammar::RuleId;

/// A shared parse result.
pub type ParseResultRef = Rc<ParseResult>;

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
pub enum ParseResultKind {
    /// `ListParseResult`: the results of a sequence.
    List(Vec<ParseResultRef>),
    /// `OptionalParseResult`: the result of an optional element, if it matched.
    Optional(Option<ParseResultRef>),
    /// `RepeatParseResult`: every repetition.
    Repeat(Vec<ParseResultRef>),
    /// `ChoiceParseResult`: the alternative that matched and its position.
    Choice { result: ParseResultRef, selected: usize },
    /// `IdentifierParseResult`: the identifier, unquoted and folded.
    Identifier(String),
    /// `KeywordParseResult`: the keyword as written.
    Keyword(String),
    /// `OperatorParseResult`.
    Operator(String),
    /// `NumberParseResult`: the number as written.
    Number(String),
    /// `StringLiteralParseResult`: the contents between the quotes and the prefix kind.
    String {
        text: String,
        string_type: SpecialStringCharacter,
    },
    /// `EndOfInputParseResult`.
    EndOfInput,
}

/// One node of the parse tree (DuckDB's `ParseResult`).
#[derive(Debug)]
pub struct ParseResult {
    /// The rule that produced the result; the transformer runs that rule's transform.
    pub rule: Option<RuleId>,
    /// The name of the rule or matcher that produced the result (empty if none).
    pub name: &'static str,
    /// Where the result starts in the query.
    pub offset: Option<usize>,
    /// The extent of the result: a token's length, or the enclosing extent of children.
    pub length: Option<usize>,
    /// Set when a collapsible rule handed this result out in place of its own.
    pub collapsed: Cell<bool>,
    pub kind: ParseResultKind,
}

impl Drop for ParseResult {
    /// Drops the subtree without recursing once per level: a deeply nested statement
    /// (30,000 nested `CASE`s) would overflow the stack. Children only this result holds
    /// are unlinked onto an explicit stack and dropped from there; shared ones (the packrat
    /// cache hands results to several parents) only lose a reference.
    fn drop(&mut self) {
        let mut pending: Vec<ParseResultRef> = Vec::new();
        take_children(&mut self.kind, &mut pending);
        while let Some(child) = pending.pop() {
            if let Ok(mut owned) = Rc::try_unwrap(child) {
                take_children(&mut owned.kind, &mut pending);
            }
        }
    }
}

/// Moves the children of `kind` to `pending`, leaving it without any.
fn take_children(kind: &mut ParseResultKind, pending: &mut Vec<ParseResultRef>) {
    match std::mem::replace(kind, ParseResultKind::EndOfInput) {
        ParseResultKind::List(children) | ParseResultKind::Repeat(children) => pending.extend(children),
        ParseResultKind::Optional(Some(child)) | ParseResultKind::Choice { result: child, .. } => {
            pending.push(child);
        }
        other => *kind = other,
    }
}

/// The depth of the parse tree under `root` (a leaf is 1), counted without recursion; the
/// count stops at `limit + 1`.
pub fn tree_depth(root: &ParseResult, limit: usize) -> usize {
    let mut deepest = 0;
    let mut pending: Vec<(&ParseResult, usize)> = vec![(root, 1)];
    while let Some((node, depth)) = pending.pop() {
        deepest = deepest.max(depth);
        if deepest > limit {
            return deepest;
        }
        match &node.kind {
            ParseResultKind::List(children) | ParseResultKind::Repeat(children) => {
                pending.extend(children.iter().map(|child| (child.as_ref(), depth + 1)));
            }
            ParseResultKind::Optional(Some(child)) | ParseResultKind::Choice { result: child, .. } => {
                pending.push((child.as_ref(), depth + 1));
            }
            _ => {}
        }
    }
    deepest
}

impl ParseResult {
    pub fn new(kind: ParseResultKind, offset: Option<usize>, length: Option<usize>) -> Self {
        Self {
            rule: None,
            name: "",
            offset,
            length,
            collapsed: Cell::new(false),
            kind,
        }
    }

    /// A composite result whose extent encloses its children's (`EncloseChild`).
    pub fn composite(kind: ParseResultKind, offset: Option<usize>) -> Self {
        let mut result = Self::new(kind, offset, None);
        if let Some(start) = offset {
            let mut end: Option<usize> = None;
            let mut enclose = |child: &Self| {
                if let Some(child_offset) = child.offset {
                    let child_end = child_offset + child.length.unwrap_or(0);
                    end = Some(end.map_or(child_end, |end| end.max(child_end)).max(start));
                }
            };
            match &result.kind {
                ParseResultKind::List(children) | ParseResultKind::Repeat(children) => {
                    for child in children {
                        enclose(child);
                    }
                }
                ParseResultKind::Optional(Some(child)) | ParseResultKind::Choice { result: child, .. } => {
                    enclose(child);
                }
                _ => {}
            }
            result.length = end.map(|end| end - start);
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
            ParseResultKind::Optional(result) => Ok(result.as_deref()),
            _ => Err(self.cast_error(ParseResultType::Optional)),
        }
    }

    /// `Cast<RepeatParseResult>().children`.
    pub fn repeat(&self) -> Result<&[ParseResultRef]> {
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
    pub fn parens_content(&self) -> Result<&Self> {
        self.list()?.child(1)
    }

    /// `ExtractParseResultsFromList`: the elements of `List(D) <- D (',' D)* ','?`.
    pub fn list_elements(&self) -> Result<Vec<&Self>> {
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
        self.offset.map(|offset| (offset, self.length.unwrap_or(0)))
    }
}

/// A list parse result (DuckDB's `ListParseResult`), with accessors for its children.
#[derive(Clone, Copy, Debug)]
pub struct List<'a> {
    pub children: &'a [ParseResultRef],
}

impl<'a> List<'a> {
    /// `GetChild`.
    pub fn child(&self, index: usize) -> Result<&'a ParseResult> {
        self.children
            .get(index)
            .map(AsRef::as_ref)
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
    pub fn optional(&self, index: usize) -> Result<Option<&'a ParseResult>> {
        self.child(index)?.optional()
    }

    /// `Child<ChoiceParseResult>(index).result`.
    pub fn choice(&self, index: usize) -> Result<&'a ParseResult> {
        self.child(index)?.choice()
    }

    /// `Child<RepeatParseResult>(index).children`.
    pub fn repeat(&self, index: usize) -> Result<&'a [ParseResultRef]> {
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
