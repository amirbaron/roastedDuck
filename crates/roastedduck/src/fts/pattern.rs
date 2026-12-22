//! `fts_analyze_pattern`: checks a wildcard or regex pattern and finds the literal to look up in the
//! index's sidecar tables.

use roastedduck_common::Result;
use roastedduck_function::{FunctionState, NullHandling, ScalarFunction};
use roastedduck_functions::scalar::executor::{addressable, str_at};
use roastedduck_functions::scalar::string::regexp;
use roastedduck_types::{DataChunk, LogicalType, Vector};

/// The longest repetition RE2 accepts.
const MAX_REPETITIONS: u32 = 1000;

/// A part of a pattern, as far as the choice of the literal depends on it.
#[derive(Clone, Copy, PartialEq)]
enum Token<'a> {
    Literal(&'a str),
    /// Something that matches more than one text.
    Open,
    /// Makes the token before it optional or repeated.
    Quantifier,
}

/// Where a literal is looked up: in the table of prefixes or in that of three-character grams.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Lookup {
    Prefix,
    Gram,
}

impl Lookup {
    const fn name(self) -> &'static str {
        match self {
            Self::Prefix => "prefix",
            Self::Gram => "gram",
        }
    }
}

struct Analysis {
    /// The regex a whole term has to match.
    verification: Vec<u8>,
    lookup: Lookup,
    literal: String,
}

type Parsed<'a, T> = std::result::Result<T, &'static str>;

/// The pattern's characters with the byte offset of each.
struct Characters<'a> {
    text: &'a str,
    position: usize,
}

impl<'a> Characters<'a> {
    fn next(&mut self) -> Option<&'a str> {
        let length = self.text[self.position..].chars().next()?.len_utf8();
        self.position += length;
        Some(&self.text[self.position - length..self.position])
    }
}

fn parse_wildcard(pattern: &str) -> Parsed<'_, (Vec<Token<'_>>, Vec<u8>)> {
    let mut characters = Characters {
        text: pattern,
        position: 0,
    };
    let mut tokens = Vec::new();
    let mut regex = Vec::new();
    while let Some(character) = characters.next() {
        let literal = match character {
            "*" => {
                regex.extend_from_slice(b".*");
                tokens.push(Token::Open);
                continue;
            }
            "?" => {
                regex.push(b'.');
                tokens.push(Token::Open);
                continue;
            }
            "\\" => characters
                .next()
                .ok_or("wildcard pattern must not end with an escape character")?,
            _ => character,
        };
        regexp::quote_meta(literal.as_bytes(), &mut regex);
        tokens.push(Token::Literal(literal));
    }
    Ok((tokens, regex))
}

fn is_ascii_alphanumeric(character: &str) -> bool {
    matches!(character.as_bytes(), [byte] if byte.is_ascii_alphanumeric())
}

/// Reads the rest of a character class after its `[`.
fn parse_class(characters: &mut Characters<'_>) -> Parsed<'static, ()> {
    const INVALID: &str = "regex pattern contains an invalid character class";
    let mut has_content = false;
    let mut has_unsupported_escape = false;
    let mut has_nested_class = false;
    loop {
        match characters.next() {
            Some("]") if has_content => break,
            None | Some("]") => return Err(INVALID),
            Some("\\") => {
                let escaped = characters.next().ok_or(INVALID)?;
                has_unsupported_escape |= is_ascii_alphanumeric(escaped);
                has_nested_class |= escaped == "[";
            }
            Some(character) => has_nested_class |= character == "[",
        }
        has_content = true;
    }
    if has_unsupported_escape {
        return Err("regex character classes contain an unsupported escape sequence");
    }
    if has_nested_class {
        return Err("regex pattern contains unsupported character class syntax");
    }
    Ok(())
}

/// A decimal number, stopping to count above the supported maximum.
fn parse_repetitions(text: &str) -> Option<u32> {
    if text.is_empty() {
        return None;
    }
    text.bytes().try_fold(0u32, |value, byte| {
        byte.is_ascii_digit()
            .then(|| (value * 10 + u32::from(byte - b'0')).min(MAX_REPETITIONS + 1))
    })
}

/// Reads the rest of a bounded repetition after its `{`.
fn parse_bounds(characters: &mut Characters<'_>) -> Parsed<'static, ()> {
    const INVALID: &str = "regex pattern contains an invalid quantifier";
    let rest = &characters.text[characters.position..];
    let bounds = &rest[..rest.find('}').ok_or(INVALID)?];
    characters.position += bounds.len() + 1;
    let (minimum, maximum) = match bounds.split_once(',') {
        Some((minimum, maximum)) => (minimum, Some(maximum)),
        None => (bounds, None),
    };
    let minimum = parse_repetitions(minimum).ok_or(INVALID)?;
    if minimum > MAX_REPETITIONS {
        return Err("regex quantifier exceeds the supported repetition limit");
    }
    if let Some(maximum) = maximum.filter(|maximum| !maximum.is_empty())
        && !parse_repetitions(maximum).is_some_and(|maximum| (minimum..=MAX_REPETITIONS).contains(&maximum))
    {
        return Err("regex pattern contains an invalid quantifier range");
    }
    Ok(())
}

fn parse_regex(pattern: &str) -> Parsed<'_, Vec<Token<'_>>> {
    const NO_ATOM: &str = "regex pattern contains a quantifier without an atom";
    let mut characters = Characters {
        text: pattern,
        position: 0,
    };
    let mut tokens = Vec::new();
    while let Some(character) = characters.next() {
        let token = match character {
            "\\" => {
                let escaped = characters
                    .next()
                    .ok_or("regex pattern must not end with an escape character")?;
                if is_ascii_alphanumeric(escaped) {
                    return Err("regex pattern contains an unsupported escape sequence");
                }
                Token::Literal(escaped)
            }
            "[" => {
                parse_class(&mut characters)?;
                Token::Open
            }
            "*" | "+" | "?" | "{" => {
                if tokens.last().is_none_or(|&last| last == Token::Quantifier) {
                    return Err(NO_ATOM);
                }
                if character == "{" {
                    parse_bounds(&mut characters)?;
                }
                Token::Quantifier
            }
            "(" | ")" | "|" | "^" | "$" => return Err("regex pattern contains unsupported syntax"),
            "]" | "}" => return Err(NO_ATOM),
            "." => Token::Open,
            _ => Token::Literal(character),
        };
        tokens.push(token);
    }
    Ok(tokens)
}

/// The literal every match contains: the pattern's start if it has two characters or more, else the
/// first of the longest ones of at least three.
fn select_literal(tokens: &[Token<'_>]) -> Option<(Lookup, String)> {
    let mut longest: Option<(usize, String)> = None;
    let mut start = 0;
    while start < tokens.len() {
        let run: Vec<&str> = tokens[start..]
            .iter()
            .enumerate()
            .map_while(|(offset, token)| match token {
                Token::Literal(text) if tokens.get(start + offset + 1) != Some(&Token::Quantifier) => {
                    Some(*text)
                }
                _ => None,
            })
            .collect();
        if start == 0 && run.len() >= 2 {
            return Some((Lookup::Prefix, run.concat()));
        }
        if run.len() >= 3 && longest.as_ref().is_none_or(|&(length, _)| run.len() > length) {
            longest = Some((run.len(), run.concat()));
        }
        start += run.len() + 1;
    }
    longest.map(|(_, literal)| (Lookup::Gram, literal))
}

fn analyze(pattern: &str, mode: &str) -> Parsed<'static, Analysis> {
    if pattern.is_empty() {
        return Err("pattern must not be empty");
    }
    let (tokens, verification) = if mode.eq_ignore_ascii_case("wildcard") {
        parse_wildcard(pattern)?
    } else if mode.eq_ignore_ascii_case("regex") {
        (parse_regex(pattern)?, pattern.as_bytes().to_vec())
    } else {
        return Err("pattern mode must be wildcard or regex");
    };
    let (lookup, literal) = select_literal(&tokens).ok_or(
        "pattern must contain a leading literal prefix of at least two characters or a mandatory literal \
         run of at least three characters",
    )?;
    if !regexp::is_valid(&verification) {
        return Err("regex pattern is invalid");
    }
    Ok(Analysis {
        verification,
        lookup,
        literal,
    })
}

#[allow(clippy::unnecessary_wraps)] // the signature of scalar functions
fn execute(args: &DataChunk, _: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let patterns = addressable(args.column(0), args.len());
    let modes = addressable(args.column(1), args.len());
    result.reset_flat(args.len());
    for row in 0..args.len() {
        let analysis = match (str_at(&patterns, row), str_at(&modes, row)) {
            (None, _) => Err("pattern must not be NULL"),
            (_, None) => Err("pattern mode must be wildcard or regex"),
            (Some(pattern), Some(mode)) => match (str::from_utf8(pattern), str::from_utf8(mode)) {
                (Ok(pattern), Ok(mode)) => analyze(pattern, mode),
                _ => Err("regex pattern is invalid"),
            },
        };
        let fields: [Option<&[u8]>; 4] = match &analysis {
            Ok(analysis) => [
                Some(&analysis.verification),
                Some(analysis.lookup.name().as_bytes()),
                Some(analysis.literal.as_bytes()),
                None,
            ],
            Err(message) => [Some(b""), None, None, Some(message.as_bytes())],
        };
        for (child, field) in result.struct_children_mut().into_iter().flatten().zip(fields) {
            match field {
                Some(text) => {
                    let text = child.add_string(text);
                    child.values_mut()[row] = text;
                }
                None => child.set_null(row),
            }
        }
    }
    Ok(())
}

pub(super) fn function() -> ScalarFunction {
    let fields = [
        "verification_pattern",
        "lookup_kind",
        "lookup_literal",
        "error_message",
    ];
    let mut function = ScalarFunction::new(
        "fts_analyze_pattern",
        vec![LogicalType::VARCHAR; 2],
        LogicalType::struct_type(fields.map(|name| (name.into(), LogicalType::VARCHAR)).into()),
        execute,
    );
    function.null_handling = NullHandling::Special;
    function
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(pattern: &str, mode: &str) -> std::result::Result<(Lookup, String), &'static str> {
        analyze(pattern, mode).map(|analysis| (analysis.lookup, analysis.literal))
    }

    #[test]
    fn the_literal_is_the_prefix_or_the_first_longest_run() {
        assert_eq!(lookup("ab*cdef", "Wildcard"), Ok((Lookup::Prefix, "ab".into())));
        assert_eq!(lookup("a*bcd?efg", "wildcard"), Ok((Lookup::Gram, "bcd".into())));
        assert_eq!(lookup("*bcd?efgh", "wildcard"), Ok((Lookup::Gram, "efgh".into())));
        assert_eq!(lookup(r"\*\*x", "wildcard"), Ok((Lookup::Prefix, "**x".into())));
        assert_eq!(lookup("ab?cdé", "regex"), Ok((Lookup::Gram, "cdé".into())));
        assert_eq!(lookup("abc{2,}", "regex"), Ok((Lookup::Prefix, "ab".into())));
    }

    #[test]
    fn unsupported_patterns_are_rejected() {
        for (pattern, message) in [
            ("a**", "regex pattern contains a quantifier without an atom"),
            ("abc{2,1}", "regex pattern contains an invalid quantifier range"),
            (
                "abc{1001}",
                "regex quantifier exceeds the supported repetition limit",
            ),
            ("abc{x}", "regex pattern contains an invalid quantifier"),
            ("abc[]", "regex pattern contains an invalid character class"),
            (
                "abc[\\d[]",
                "regex character classes contain an unsupported escape sequence",
            ),
            (
                "abc[[]",
                "regex pattern contains unsupported character class syntax",
            ),
            ("(abc)", "regex pattern contains unsupported syntax"),
            ("abc[z-a]", "regex pattern is invalid"),
        ] {
            assert_eq!(lookup(pattern, "regex"), Err(message), "{pattern}");
        }
    }
}
