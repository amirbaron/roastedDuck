//! The literals of a grammar (DuckDB's `GrammarLiteralTable`,
//! `keyword_helper/grammar_literal_table.cpp`, with `LiteralInfo` and
//! `keyword_categories_t`): every keyword and symbol the grammar matches literally gets an
//! id, and keywords carry the categories they belong to.

use std::collections::HashMap;

use roastedduck_common::{Error, Result};

/// The keyword categories of a literal, as a bit set (DuckDB's `keyword_categories_t`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct KeywordCategories(pub u8);

impl KeywordCategories {
    pub const NONE: Self = Self(0);
    pub const UNRESERVED: Self = Self(1 << 0);
    pub const RESERVED: Self = Self(1 << 1);
    pub const TYPE_FUNC: Self = Self(1 << 2);
    pub const COL_NAME: Self = Self(1 << 3);
    pub const TYPE_NAME: Self = Self(1 << 4);
    /// Keywords that can be a column alias without `AS` (orthogonal to the others).
    pub const BARE_LABEL: Self = Self(1 << 5);

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// What the grammar knows about a word or symbol (DuckDB's `LiteralInfo`): its literal id
/// (0 for words the grammar does not spell) and its keyword categories.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct LiteralInfo {
    pub literal_id: u16,
    pub categories: KeywordCategories,
}

impl LiteralInfo {
    pub const fn is_keyword(self) -> bool {
        !self.categories.is_empty()
    }

    pub const fn has_any_flags(self, mask: KeywordCategories) -> bool {
        self.categories.intersects(mask)
    }
}

/// The case-insensitive key of a literal (`case_insensitive_map_t`, ASCII folding).
fn key(text: &str) -> String {
    text.to_ascii_lowercase()
}

/// `GrammarLiteralTable`.
#[derive(Debug, Default)]
pub struct LiteralTable {
    literals: HashMap<String, LiteralInfo>,
    max_literal_length: usize,
}

impl LiteralTable {
    /// `Register`: gives `text` an id if it has none yet and adds `categories`.
    pub fn register(&mut self, text: &str, categories: KeywordCategories) -> Result<()> {
        let key = key(text);
        let next_id = self.literals.len() + 1;
        if let Some(info) = self.literals.get_mut(&key) {
            info.categories = info.categories.union(categories);
            return Ok(());
        }
        let literal_id =
            u16::try_from(next_id).map_err(|_| Error::invalid_input("Grammar has too many distinct literals"))?;
        self.max_literal_length = self.max_literal_length.max(text.len());
        self.literals.insert(
            key,
            LiteralInfo {
                literal_id,
                categories,
            },
        );
        Ok(())
    }

    /// `Lookup`.
    pub fn lookup(&self, text: &str) -> LiteralInfo {
        if text.len() > self.max_literal_length {
            return LiteralInfo::default();
        }
        if text.bytes().any(|c| c.is_ascii_uppercase()) {
            return self.literals.get(&key(text)).copied().unwrap_or_default();
        }
        self.literals.get(text).copied().unwrap_or_default()
    }
}
