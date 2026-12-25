//! The collations of DuckDB's ICU extension (`extension/icu/collation`): the Unicode
//! Collation Algorithm over the Unicode Consortium's collation data. A [`Collator`] writes
//! the sort key of a string, which binary comparison orders the way the locale does.

mod collator;
mod data;
mod elements;
mod locales;
mod normalizer;
mod sort_key;

pub use collator::{Collator, SortKeyBuffer};

/// `CollationStrength`: the last level that makes two strings differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Strength {
    Primary,
    Secondary,
    Tertiary,
    Quaternary,
    Identical,
}

/// Which case is ordered first when only the case differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaseFirst {
    Default,
    Lower,
    Upper,
}

/// The last group of characters that are variable; each group includes the ones before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaxVariable {
    Space,
    Punctuation,
    Symbol,
    Currency,
}

/// `CollationSettings`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub strength: Strength,
    /// Whether to add a separate case level after the secondary level.
    pub case_level: bool,
    pub case_first: CaseFirst,
    /// Whether variable weights (punctuation, symbols...) are shifted to the quaternary level.
    pub alternate_shifted: bool,
    /// Which characters are variable when `alternate_shifted` is set.
    pub max_variable: MaxVariable,
    /// Whether secondary weights are compared backwards, as in Canadian French.
    pub backward_secondary: bool,
    /// Whether text that is not in canonical order is normalized before it is collated.
    pub normalization: bool,
}

impl Settings {
    /// The settings of the root collation.
    pub const ROOT: Self = Self {
        strength: Strength::Tertiary,
        case_level: false,
        case_first: CaseFirst::Default,
        alternate_shifted: false,
        max_variable: MaxVariable::Punctuation,
        backward_secondary: false,
        normalization: false,
    };
}
