//! The completion candidates of `sql_auto_complete` (DuckDB's `AutoCompleteCandidate` and
//! `SuggestionState`, `autocomplete_catalog_provider.hpp`). What the grammar suggests comes
//! from the parser's PEG matcher (`roastedduck_parser::peg`); these are the candidates the
//! catalog fills in and the scoring ranks.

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
    pub candidate: roastedduck_common::ByteString,
    /// The type being suggested.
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
        candidate: impl Into<roastedduck_common::ByteString>,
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

    /// An identifier candidate (the defaults of DuckDB's constructor).
    pub fn identifier(
        candidate: impl Into<roastedduck_common::ByteString>,
        suggestion_type: SuggestionState,
        score_bonus: i32,
    ) -> Self {
        Self::new(candidate, suggestion_type, score_bonus, CandidateType::Identifier)
    }
}
