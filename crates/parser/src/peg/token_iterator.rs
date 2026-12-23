//! A cursor over the tokens of a query (DuckDB's `TokenIterator`,
//! `src/parser/token_iterator.cpp`).

use roastedduck_common::{Error, Result};

use super::keyword_helper::KeywordHelper;
use super::tokenizer::{MatcherToken, TokenType};

/// `TokenIterator`.
#[derive(Debug)]
pub struct TokenIterator {
    pub tokens: Vec<MatcherToken>,
    position: usize,
}

impl TokenIterator {
    /// Takes the tokens and computes the grammar literal of each (`GetLiteralInfo`).
    pub fn new(mut tokens: Vec<MatcherToken>, keyword_helper: &KeywordHelper) -> Self {
        for token in &mut tokens {
            token.literal = keyword_helper.lookup(&token.text);
        }
        Self { tokens, position: 0 }
    }

    pub const fn position(&self) -> usize {
        self.position
    }

    pub fn len(&self) -> usize {
        self.tokens.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    /// `Current`.
    pub fn current(&self) -> Option<&MatcherToken> {
        self.tokens.get(self.position)
    }

    /// The tokens from the current one on.
    pub fn remaining(&self) -> &[MatcherToken] {
        self.tokens.get(self.position..).unwrap_or_default()
    }

    /// `AtEnd`.
    pub fn at_end(&self) -> bool {
        self.current().is_none_or(|token| token.ty == TokenType::EndOfInput)
    }

    /// `GetToken`.
    pub fn token(&self, index: usize) -> Result<&MatcherToken> {
        self.tokens.get(index).ok_or_else(|| {
            Error::internal(format!(
                "Token index {index} is out of range (size {})",
                self.tokens.len()
            ))
        })
    }

    /// `Previous`.
    pub fn previous(&self) -> Result<&MatcherToken> {
        if self.position == 0 {
            return Err(Error::internal("TokenIterator has no previous token"));
        }
        self.token(self.position - 1)
    }

    /// `SetPosition`.
    pub fn set_position(&mut self, position: usize) -> Result<()> {
        if position > self.tokens.len() {
            return Err(Error::internal(format!(
                "Token position {position} is out of range (size {})",
                self.tokens.len()
            )));
        }
        self.position = position;
        Ok(())
    }

    /// `EndOffset`: the byte offset just past the last token.
    pub fn end_offset(&self) -> usize {
        self.tokens.last().map_or(0, |token| token.offset + token.length)
    }

    /// `ConsumedEndOffset`: the byte offset just past the last consumed token.
    pub fn consumed_end_offset(&self) -> usize {
        if self.position == 0 {
            return 0;
        }
        self.tokens
            .get(self.position - 1)
            .map_or(0, |token| token.offset + token.length)
    }

    /// `ToString`: the token texts, each followed by a space.
    pub fn to_text(&self) -> String {
        let mut result = String::new();
        for token in &self.tokens {
            result.push_str(&token.text);
            result.push(' ');
        }
        result
    }
}
