//! `fts_tokenize_opensearch_standard`: the words `OpenSearch`'s standard tokenizer finds, as far as
//! duckdb-fts follows it.

use roastedduck_common::Result;
use roastedduck_function::{FunctionState, ScalarFunction};
use roastedduck_functions::scalar::executor::{addressable, str_at};
use roastedduck_functions::scalar::list::string_lists::StringLists;
use roastedduck_types::{DataChunk, LogicalType, Vector};

use super::unicode_data::{ASCII, RANGES};

/// What the tokenizer needs to know of a character: bits of `unicode_data`.
#[derive(Clone, Copy)]
struct Properties(u8);

impl Properties {
    const SCRIPT: u8 = 0x03;
    const HAN: u8 = 0x01;
    const HIRAGANA: u8 = 0x02;
    const KATAKANA: u8 = 0x03;
    const ALPHABETIC: u8 = 0x04;
    const DECIMAL_NUMBER: u8 = 0x08;
    const WHITESPACE: u8 = 0x10;
    const PUNCTUATION: u8 = 0x20;
    const COMBINING_MARK: u8 = 0x40;
    const EMOJI: u8 = 0x80;

    fn of(character: char) -> Self {
        let code = u32::from(character);
        if let Some(&properties) = ASCII.get(code as usize) {
            return Self(properties);
        }
        let after = RANGES.partition_point(|&(first, ..)| first <= code);
        match after.checked_sub(1).map(|index| RANGES[index]) {
            Some((_, last, properties)) if code <= last => Self(properties),
            _ => Self(0),
        }
    }

    const fn has(self, mask: u8) -> bool {
        self.0 & mask != 0
    }

    const fn script(self) -> u8 {
        self.0 & Self::SCRIPT
    }

    /// Whether the character is a word of its own.
    const fn is_single(self) -> bool {
        matches!(self.script(), Self::HAN | Self::HIRAGANA) || self.has(Self::EMOJI)
    }

    fn is_word(self, character: char) -> bool {
        const PROLONGED_SOUND_MARKS: [char; 2] = ['\u{30fc}', '\u{ff70}'];
        !self.has(Self::WHITESPACE | Self::PUNCTUATION)
            && (self.has(Self::ALPHABETIC | Self::DECIMAL_NUMBER)
                || self.script() == Self::KATAKANA
                || PROLONGED_SOUND_MARKS.contains(&character))
    }

    fn continues_word(self, character: char) -> bool {
        !self.is_single() && (self.is_word(character) || self.has(Self::COMBINING_MARK))
    }
}

/// Punctuation that belongs to a word if more of the word follows, as in `can't`.
const fn joins_word(character: char) -> bool {
    matches!(character, '\'' | '\u{2019}' | '.' | '_')
}

fn tokenize(text: &str, mut token: impl FnMut(&str)) {
    let mut start = None;
    let mut characters = text.char_indices().peekable();
    while let Some((position, character)) = characters.next() {
        let properties = Properties::of(character);
        let in_word = start.is_some();
        let belongs = if in_word && properties.has(Properties::COMBINING_MARK) {
            true
        } else if properties.is_single() {
            false
        } else if in_word && joins_word(character) {
            characters
                .peek()
                .is_some_and(|&(_, next)| Properties::of(next).continues_word(next))
        } else {
            properties.is_word(character)
        };
        if belongs {
            start.get_or_insert(position);
            continue;
        }
        if let Some(start) = start.take() {
            token(&text[start..position]);
        }
        if properties.is_single() {
            token(&text[position..position + character.len_utf8()]);
        }
    }
    if let Some(start) = start {
        token(&text[start..]);
    }
}

#[allow(clippy::unnecessary_wraps)] // the signature of scalar functions
fn execute(args: &DataChunk, _: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let input = addressable(args.column(0), args.len());
    let mut lists = StringLists::default();
    for row in 0..args.len() {
        match str_at(&input, row) {
            Some(text) => {
                for text in text.utf8_chunks() {
                    tokenize(text.valid(), |word| lists.push(word.as_bytes()));
                }
                lists.finish_list();
            }
            None => lists.push_null_list(),
        }
    }
    *result = lists.into_vector(false);
    Ok(())
}

pub(super) fn function() -> ScalarFunction {
    ScalarFunction::new(
        "fts_tokenize_opensearch_standard",
        vec![LogicalType::VARCHAR],
        LogicalType::list(LogicalType::VARCHAR),
        execute,
    )
}

#[cfg(test)]
mod tests {
    fn tokens(text: &str) -> Vec<String> {
        let mut tokens = Vec::new();
        super::tokenize(text, |token| tokens.push(token.to_owned()));
        tokens
    }

    #[test]
    fn words_and_single_characters() {
        assert_eq!(tokens("can't stop_ 3.14."), ["can't", "stop", "3.14"]);
        assert_eq!(tokens("漢字かなカナ"), ["漢", "字", "か", "な", "カナ"]);
        assert_eq!(tokens("cafe\u{301}s 🦆🦆"), ["cafe\u{301}s", "🦆", "🦆"]);
        assert_eq!(tokens("a.漢 '_x"), ["a", "漢", "x"]);
        assert_eq!(tokens(" \u{301}. "), Vec::<String>::new());
    }
}
