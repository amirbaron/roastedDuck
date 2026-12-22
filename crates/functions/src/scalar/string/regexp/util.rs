//! Regular expression support shared by the `regexp_*` functions (DuckDB's
//! `regexp_util.cpp`), emulating RE2 on top of the `regex` crate.
//!
//! RE2 and `regex` share their syntax and matching semantics (leftmost-first, linear
//! time, no backreferences or lookaround). The differences that matter are bridged here:
//! RE2's `\d`, `\w`, `\s` and `\b` are ASCII-only (they are rewritten to ASCII classes),
//! RE2 reads `[` inside a class and `&&`/`--`/`~~` literally, a `{` that does not start a
//! repetition is a literal, and `\Q...\E` quotes. Parse errors are reported with RE2's
//! messages for the common cases.

use std::fmt::Write as _;

use regex::bytes::{CaptureLocations, Regex, RegexBuilder};
use regex_syntax::ParserBuilder;
use regex_syntax::ast::ErrorKind as AstErrorKind;
use regex_syntax::hir::Hir;
use roastedduck_common::{Error, Result};
use roastedduck_types::Value;

/// The RE2 options DuckDB exposes (`RE2::Options`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RegexOptions {
    pub(crate) case_sensitive: bool,
    pub(crate) dot_nl: bool,
    pub(crate) literal: bool,
}

impl Default for RegexOptions {
    fn default() -> Self {
        Self {
            case_sensitive: true,
            dot_nl: false,
            literal: false,
        }
    }
}

/// DuckDB's `ParseRegexOptions`; `global` receives the `g` flag (`regexp_replace`) and
/// `keep` 2.0.1's `k` flag (`regexp_extract`: no match returns the input) where allowed.
pub(crate) fn parse_options(
    options: &[u8],
    target: &mut RegexOptions,
    mut global: Option<&mut bool>,
    mut keep: Option<&mut bool>,
) -> Result<()> {
    for &option in options {
        match option {
            b'c' => target.case_sensitive = true,
            b'i' => target.case_sensitive = false,
            b'l' => target.literal = true,
            b'm' | b'n' | b'p' => target.dot_nl = false,
            b's' => target.dot_nl = true,
            b'g' => match global.as_deref_mut() {
                Some(global) => *global = true,
                None => {
                    return Err(Error::invalid_input(
                        "Option 'g' (global replace) is only valid for regexp_replace",
                    ));
                }
            },
            b'k' => match keep.as_deref_mut() {
                Some(keep) => *keep = true,
                None => {
                    return Err(Error::invalid_input(
                        "Option 'k' (keep input on no match) is only valid for regexp_extract",
                    ));
                }
            },
            b' ' | b'\t' | b'\n' => {}
            other => {
                return Err(Error::invalid_input(format!(
                    "Unrecognized Regex option {}",
                    char::from(other)
                )));
            }
        }
    }
    Ok(())
}

/// The options argument's value (2.0.1's `ParseRegexOptions(const Value &, ...)`).
pub(crate) fn parse_options_value(
    value: &Value,
    target: &mut RegexOptions,
    global: Option<&mut bool>,
    keep: Option<&mut bool>,
) -> Result<()> {
    if value.is_null() {
        return Err(Error::invalid_input("Regex options field must not be NULL"));
    }
    let Some(options) = value.as_str() else {
        return Err(Error::invalid_input("Regex options field must be a string"));
    };
    parse_options(options.as_bytes(), target, global, keep)
}

/// A constant VARCHAR pattern argument (DuckDB's `TryParseConstantPattern`).
pub(crate) fn constant_pattern(constant: Option<&Option<Value>>) -> Option<String> {
    let Some(Some(value)) = constant else {
        return None;
    };
    if value.is_null() || value.logical_type().id() != roastedduck_types::LogicalTypeId::Varchar {
        return None;
    }
    value.as_str().map(str::to_owned)
}

/// The RE2 error message for a pattern `regex-syntax` rejects (best effort): `pattern`
/// is the user's pattern, `translated` its `regex` form that is parsed.
fn re2_error(pattern: &str, translated: &str) -> Option<String> {
    let Err(error) = regex_syntax::ast::parse::Parser::new().parse(translated) else {
        return None;
    };
    let span = error.span();
    let snippet = translated
        .get(span.start.offset..span.end.offset)
        .unwrap_or_default();
    let message = match error.kind() {
        AstErrorKind::GroupUnclosed => format!("missing ): {pattern}"),
        AstErrorKind::GroupUnopened => format!("unexpected ): {pattern}"),
        AstErrorKind::ClassUnclosed => {
            format!(
                "missing ]: {}",
                translated.get(span.start.offset..).unwrap_or_default()
            )
        }
        AstErrorKind::EscapeUnexpectedEof => "trailing \\".to_owned(),
        AstErrorKind::EscapeHexInvalid => {
            // RE2 stops at the digit that takes the code point past U+10FFFF.
            let mut code = 0u32;
            let mut digits = String::new();
            for c in snippet.chars() {
                digits.push(c);
                code = code
                    .saturating_mul(16)
                    .saturating_add(c.to_digit(16).unwrap_or_default());
                if code > 0x0010_FFFF {
                    break;
                }
            }
            format!("invalid escape sequence: \\x{{{digits}")
        }
        AstErrorKind::EscapeUnrecognized
        | AstErrorKind::UnsupportedBackreference
        | AstErrorKind::EscapeHexInvalidDigit
        | AstErrorKind::EscapeHexEmpty => {
            format!("invalid escape sequence: {snippet}")
        }
        AstErrorKind::RepetitionMissing => {
            // RE2 names the operator; the span can be empty, so take it from the text.
            let operator = if snippet.is_empty() {
                translated
                    .get(span.start.offset..)
                    .and_then(|rest| rest.chars().next())
                    .map(String::from)
                    .unwrap_or_default()
            } else {
                snippet.to_owned()
            };
            format!("no argument for repetition operator: {operator}")
        }
        AstErrorKind::RepetitionCountInvalid
        | AstErrorKind::RepetitionCountUnclosed
        | AstErrorKind::RepetitionCountDecimalEmpty => format!("invalid repetition size: {snippet}"),
        AstErrorKind::ClassRangeInvalid => format!("invalid character class range: {snippet}"),
        AstErrorKind::GroupNameInvalid
        | AstErrorKind::GroupNameEmpty
        | AstErrorKind::GroupNameUnexpectedEof
        | AstErrorKind::GroupNameDuplicate { .. } => format!("invalid named capture group: {snippet}"),
        AstErrorKind::UnsupportedLookAround
        | AstErrorKind::FlagUnrecognized
        | AstErrorKind::FlagUnexpectedEof => {
            format!("invalid perl operator: {snippet}")
        }
        _ => return Some(error.to_string()),
    };
    Some(message)
}

/// The names RE2 knows in `\p{...}`: `Any`, the general categories and the scripts. `regex` knows
/// more, and takes them in any case. Sorted.
#[rustfmt::skip]
const UNICODE_GROUPS: &[&str] = &[
    "Adlam", "Ahom", "Anatolian_Hieroglyphs", "Any", "Arabic", "Armenian", "Avestan", "Balinese",
    "Bamum", "Bassa_Vah", "Batak", "Bengali", "Bhaiksuki", "Bopomofo", "Brahmi", "Braille", "Buginese",
    "Buhid", "C", "Canadian_Aboriginal", "Carian", "Caucasian_Albanian", "Cc", "Cf", "Chakma", "Cham",
    "Cherokee", "Chorasmian", "Co", "Common", "Coptic", "Cs", "Cuneiform", "Cypriot", "Cypro_Minoan",
    "Cyrillic", "Deseret", "Devanagari", "Dives_Akuru", "Dogra", "Duployan", "Egyptian_Hieroglyphs",
    "Elbasan", "Elymaic", "Ethiopic", "Georgian", "Glagolitic", "Gothic", "Grantha", "Greek",
    "Gujarati", "Gunjala_Gondi", "Gurmukhi", "Han", "Hangul", "Hanifi_Rohingya", "Hanunoo", "Hatran",
    "Hebrew", "Hiragana", "Imperial_Aramaic", "Inherited", "Inscriptional_Pahlavi",
    "Inscriptional_Parthian", "Javanese", "Kaithi", "Kannada", "Katakana", "Kawi", "Kayah_Li",
    "Kharoshthi", "Khitan_Small_Script", "Khmer", "Khojki", "Khudawadi", "L", "Lao", "Latin", "Lepcha",
    "Limbu", "Linear_A", "Linear_B", "Lisu", "Ll", "Lm", "Lo", "Lt", "Lu", "Lycian", "Lydian", "M",
    "Mahajani", "Makasar", "Malayalam", "Mandaic", "Manichaean", "Marchen", "Masaram_Gondi", "Mc", "Me",
    "Medefaidrin", "Meetei_Mayek", "Mende_Kikakui", "Meroitic_Cursive", "Meroitic_Hieroglyphs", "Miao",
    "Mn", "Modi", "Mongolian", "Mro", "Multani", "Myanmar", "N", "Nabataean", "Nag_Mundari",
    "Nandinagari", "Nd", "New_Tai_Lue", "Newa", "Nko", "Nl", "No", "Nushu", "Nyiakeng_Puachue_Hmong",
    "Ogham", "Ol_Chiki", "Old_Hungarian", "Old_Italic", "Old_North_Arabian", "Old_Permic",
    "Old_Persian", "Old_Sogdian", "Old_South_Arabian", "Old_Turkic", "Old_Uyghur", "Oriya", "Osage",
    "Osmanya", "P", "Pahawh_Hmong", "Palmyrene", "Pau_Cin_Hau", "Pc", "Pd", "Pe", "Pf", "Phags_Pa",
    "Phoenician", "Pi", "Po", "Ps", "Psalter_Pahlavi", "Rejang", "Runic", "S", "Samaritan",
    "Saurashtra", "Sc", "Sharada", "Shavian", "Siddham", "SignWriting", "Sinhala", "Sk", "Sm", "So",
    "Sogdian", "Sora_Sompeng", "Soyombo", "Sundanese", "Syloti_Nagri", "Syriac", "Tagalog", "Tagbanwa",
    "Tai_Le", "Tai_Tham", "Tai_Viet", "Takri", "Tamil", "Tangsa", "Tangut", "Telugu", "Thaana", "Thai",
    "Tibetan", "Tifinagh", "Tirhuta", "Toto", "Ugaritic", "Vai", "Vithkuqi", "Wancho", "Warang_Citi",
    "Yezidi", "Yi", "Z", "Zanabazar_Square", "Zl", "Zp", "Zs",
];

/// Translates the Unicode class whose `\p` or `\P` ends before `chars[*i]` (DuckDB's
/// `ParseUnicodeGroup`), or returns RE2's error for it.
fn translate_unicode_group(chars: &[char], i: &mut usize) -> std::result::Result<String, String> {
    let start = *i - 2;
    let bad_range = |end: usize| {
        let text: String = chars[start..end].iter().collect();
        Err(format!("invalid character class range: {text}"))
    };
    let name: String = match chars.get(*i) {
        None => return bad_range(*i),
        Some('{') => {
            let Some(length) = chars[*i + 1..].iter().position(|&c| c == '}') else {
                return bad_range(chars.len());
            };
            let name = &chars[*i + 1..*i + 1 + length];
            *i += length + 2;
            name.iter().collect()
        }
        Some(&c) => {
            *i += 1;
            c.into()
        }
    };
    let (caret, name) = match name.strip_prefix('^') {
        Some(name) => (true, name),
        None => (false, name.as_str()),
    };
    if UNICODE_GROUPS.binary_search(&name).is_err() {
        return bad_range(*i);
    }
    let negated = (chars[start + 1] == 'P') != caret;
    let class = if negated { 'P' } else { 'p' };
    let not = if negated { "^" } else { "" };
    Ok(match name {
        // Without the unassigned characters, which `regex` includes.
        "C" => format!(r"[{not}\p{{Cc}}\p{{Cf}}\p{{Co}}]"),
        // The surrogates: no valid string has one.
        "Cs" if negated => r"\p{Any}".to_owned(),
        "Cs" => r"[^\p{Any}]".to_owned(),
        _ => format!(r"\{class}{{{name}}}"),
    })
}

/// Rewrites RE2-only syntax into the `regex` crate's equivalent (see the module docs), or
/// returns RE2's error for a class it does not know.
fn translate(pattern: &str) -> std::result::Result<String, String> {
    const DIGIT: &str = "0-9";
    const WORD: &str = "0-9A-Za-z_";
    const SPACE: &str = "\\t\\n\\x0C\\r ";
    let mut out = String::with_capacity(pattern.len() + 16);
    let chars: Vec<char> = pattern.chars().collect();
    let mut in_class = false;
    let mut class_start = 0usize;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        match c {
            '\\' => {
                let Some(&next) = chars.get(i) else {
                    out.push('\\');
                    continue;
                };
                i += 1;
                let class = |set: &str, negated: bool| -> String {
                    match (in_class, negated) {
                        (true, false) => set.to_owned(),
                        (_, true) => format!("[^{set}]"),
                        (false, false) => format!("[{set}]"),
                    }
                };
                match next {
                    // RE2's single byte escape includes newlines. Scope the
                    // byte mode to this one atom so '.' still matches a scalar.
                    'C' if !in_class => out.push_str("(?s-u:.)"),
                    'd' => out.push_str(&class(DIGIT, false)),
                    'D' => out.push_str(&class(DIGIT, true)),
                    'w' => out.push_str(&class(WORD, false)),
                    'W' => out.push_str(&class(WORD, true)),
                    's' => out.push_str(&class(SPACE, false)),
                    'S' => out.push_str(&class(SPACE, true)),
                    'b' if !in_class => out.push_str("(?-u:\\b)"),
                    'B' if !in_class => out.push_str("(?-u:\\B)"),
                    'Q' => {
                        let mut literal = String::new();
                        while i < chars.len() {
                            if chars[i] == '\\' && chars.get(i + 1) == Some(&'E') {
                                i += 2;
                                break;
                            }
                            literal.push(chars[i]);
                            i += 1;
                        }
                        out.push_str(&regex::escape(&literal));
                    }
                    // `\x{...}` is one escape: its braces are not a repetition.
                    'x' if chars.get(i) == Some(&'{') => {
                        out.push_str("\\x");
                        while i < chars.len() {
                            out.push(chars[i]);
                            i += 1;
                            if chars[i - 1] == '}' {
                                break;
                            }
                        }
                    }
                    'p' | 'P' => out.push_str(&translate_unicode_group(&chars, &mut i)?),
                    // RE2's octal escapes: `\0` plus up to two octal digits, or `\1`-`\7`
                    // followed by an octal digit (a lone `\1` is a backreference).
                    '0'..='7' if next == '0' || chars.get(i).is_some_and(|c| ('0'..='7').contains(c)) => {
                        let mut code = next.to_digit(8).unwrap_or_default();
                        for _ in 0..2 {
                            match chars.get(i).and_then(|c| c.to_digit(8)) {
                                Some(digit) => {
                                    code = code * 8 + digit;
                                    i += 1;
                                }
                                None => break,
                            }
                        }
                        let _ = write!(out, "\\x{{{code:X}}}");
                    }
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
                // RE2 reads a `-` after a class escape (`[\w-.]`) as a literal, which
                // the expanded class would turn into a range.
                if in_class
                    && matches!(next, 'd' | 'D' | 'w' | 'W' | 's' | 'S' | 'p' | 'P')
                    && chars.get(i) == Some(&'-')
                    && chars.get(i + 1).is_some_and(|&c| c != ']')
                {
                    out.push_str("\\-");
                    i += 1;
                }
            }
            '[' if !in_class => {
                in_class = true;
                out.push('[');
                if chars.get(i) == Some(&'^') {
                    out.push('^');
                    i += 1;
                }
                class_start = i;
                if chars.get(i) == Some(&']') {
                    out.push_str("\\]");
                    i += 1;
                }
            }
            '[' if chars.get(i) == Some(&':') => {
                // A POSIX class such as `[:alpha:]`.
                out.push('[');
                while i < chars.len() {
                    out.push(chars[i]);
                    i += 1;
                    if chars[i - 1] == ']' {
                        break;
                    }
                }
            }
            '[' => out.push_str("\\["),
            ']' if in_class && i > class_start => {
                in_class = false;
                out.push(']');
            }
            '&' | '~' | '-' if in_class && chars.get(i) == Some(&c) => {
                out.push('\\');
                out.push(c);
            }
            '{' if !in_class && !starts_repetition(&chars[i..]) => out.push_str("\\{"),
            _ => out.push(c),
        }
    }
    Ok(out)
}

/// RE2's error for stacked repetition operators (`a**`, `a++`, `a{2}*`): Perl syntax
/// does not allow them.
fn stacked_repetition(pattern: &str) -> Option<String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut last_repeat: Option<usize> = None;
    let mut in_class = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let mut repeat = None;
        match c {
            '\\' => {
                if chars.get(i + 1) == Some(&'Q') {
                    i += 2;
                    while i < chars.len() && !(chars[i] == '\\' && chars.get(i + 1) == Some(&'E')) {
                        i += 1;
                    }
                }
                i += 2;
                last_repeat = None;
                continue;
            }
            '[' if !in_class => {
                in_class = true;
                i += 1;
                if chars.get(i) == Some(&'^') {
                    i += 1;
                }
                if chars.get(i) == Some(&']') {
                    i += 1;
                }
                last_repeat = None;
                continue;
            }
            ']' if in_class => in_class = false,
            _ if in_class => {}
            '*' | '+' | '?' => repeat = Some(i + 1),
            '{' if starts_repetition(&chars[i + 1..]) => {
                let close = chars[i..]
                    .iter()
                    .position(|&c| c == '}')
                    .map_or(chars.len(), |p| i + p + 1);
                repeat = Some(close);
            }
            _ => {}
        }
        let Some(mut end) = repeat else {
            last_repeat = None;
            i += 1;
            continue;
        };
        if chars.get(end) == Some(&'?') {
            end += 1;
        }
        if let Some(start) = last_repeat {
            let text: String = chars[start..end].iter().collect();
            return Some(format!("bad repetition operator: {text}"));
        }
        last_repeat = Some(i);
        i = end;
    }
    None
}

/// Whether `rest` (after a `{`) is a counted repetition `n}`, `n,}` or `n,m}`.
fn starts_repetition(rest: &[char]) -> bool {
    let digits = rest.iter().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return false;
    }
    match rest.get(digits) {
        Some('}') => true,
        Some(',') => {
            let more = rest[digits + 1..]
                .iter()
                .take_while(|c| c.is_ascii_digit())
                .count();
            rest.get(digits + 1 + more) == Some(&'}')
        }
        _ => false,
    }
}

/// `pattern` in the syntax of the `regex` crate, or RE2's error for it.
fn regex_source(pattern: &[u8], options: RegexOptions) -> Result<String> {
    let text = String::from_utf8_lossy(pattern);
    if options.literal {
        return Ok(regex::escape(&text));
    }
    if let Some(message) = stacked_repetition(&text) {
        return Err(Error::invalid_input(message));
    }
    let translated = translate(&text).map_err(Error::invalid_input)?;
    if let Some(message) = re2_error(&text, &translated) {
        return Err(Error::invalid_input(message));
    }
    Ok(translated)
}

/// Compiles `pattern` like `RE2(pattern, options)`; `full` anchors it at both ends (for
/// `FullMatch`).
pub(crate) fn compile(pattern: &[u8], options: RegexOptions, full: bool) -> Result<Regex> {
    let mut source = regex_source(pattern, options)?;
    if full {
        source = format!("^(?:{source})$");
    }
    RegexBuilder::new(&source)
        .case_insensitive(!options.case_sensitive)
        .dot_matches_new_line(options.dot_nl)
        .build()
        .map_err(|error| Error::invalid_input(error.to_string()))
}

/// Whether RE2 accepts the pattern (`RE2::ok`), with its default options.
pub fn is_valid(pattern: &[u8]) -> bool {
    compile(pattern, RegexOptions::default(), false).is_ok()
}

/// The syntax tree of a pattern that `compile` accepts.
pub(super) fn parse(pattern: &[u8], options: RegexOptions) -> Result<Hir> {
    ParserBuilder::new()
        .utf8(false)
        .case_insensitive(!options.case_sensitive)
        .dot_matches_new_line(options.dot_nl)
        .build()
        .parse(&regex_source(pattern, options)?)
        .map_err(|error| Error::invalid_input(error.to_string()))
}

/// The number of capturing groups (`RE2::NumberOfCapturingGroups`).
pub(crate) fn group_count(regex: &Regex) -> usize {
    regex.captures_len() - 1
}

/// The highest `\N` in a rewrite string (`RE2::MaxSubmatch`).
pub(crate) fn max_submatch(rewrite: &[u8]) -> usize {
    let mut max = 0;
    let mut i = 0;
    while i < rewrite.len() {
        if rewrite[i] == b'\\' {
            i += 1;
            if let Some(digit) = rewrite.get(i).filter(|c| c.is_ascii_digit()) {
                max = max.max(usize::from(digit - b'0'));
            }
        }
        i += 1;
    }
    max
}

/// Appends `rewrite` with `\N` replaced by group N (`RE2::Rewrite`); `false` on an invalid
/// rewrite (whatever was appended stays).
pub(crate) fn rewrite(
    out: &mut Vec<u8>,
    rewrite: &[u8],
    input: &[u8],
    captures: &CaptureLocations,
    groups: usize,
) -> bool {
    let mut i = 0;
    while i < rewrite.len() {
        let c = rewrite[i];
        i += 1;
        if c != b'\\' {
            out.push(c);
            continue;
        }
        match rewrite.get(i) {
            Some(digit) if digit.is_ascii_digit() => {
                let n = usize::from(digit - b'0');
                if n >= groups {
                    return false;
                }
                if let Some((start, end)) = captures.get(n) {
                    out.extend_from_slice(&input[start..end]);
                }
            }
            Some(b'\\') => out.push(b'\\'),
            _ => return false,
        }
        i += 1;
    }
    true
}

/// The byte length of the UTF-8 character starting at `base` (DuckDB's
/// `AdvanceOneUTF8Basic`).
pub(crate) fn advance_one_utf8(input: &[u8], base: usize) -> usize {
    let Some(&first) = input.get(base) else {
        return 1;
    };
    let length = match first {
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        // A byte match can leave us on a continuation byte.
        _ => 1,
    };
    if length > input.len() - base { 1 } else { length }
}

/// Check the completed output. A global replacement can remove all the
/// bytes of a multi-byte character in separate matches.
pub(crate) fn verify_result(bytes: &[u8]) -> Result<()> {
    std::str::from_utf8(bytes).map(|_| ()).map_err(|_| {
        Error::invalid_input("Regular expression result is not valid UTF-8 - \\C matched part of a character")
    })
}

/// `RE2::QuoteMeta`: escapes everything but ASCII letters, digits, `_` and non-ASCII
/// bytes; NUL becomes `\x00`.
pub fn quote_meta(input: &[u8], out: &mut Vec<u8>) {
    for &byte in input {
        if byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80 {
            out.push(byte);
        } else if byte == 0 {
            out.extend_from_slice(b"\\x00");
        } else {
            out.push(b'\\');
            out.push(byte);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translation_matches_re2_syntax() {
        assert_eq!(translate(r"\d+\b").unwrap(), r"[0-9]+(?-u:\b)");
        assert_eq!(translate(r"[\d\s]").unwrap(), "[0-9\\t\\n\\x0C\\r ]");
        assert_eq!(translate("a{,").unwrap(), "a\\{,");
        assert_eq!(translate("a{2,3}").unwrap(), "a{2,3}");
        assert_eq!(translate("[]a[]").unwrap(), "[\\]a\\[]");
        assert_eq!(translate(r"\Qa.b\E").unwrap(), r"a\.b");
        assert_eq!(
            translate(r"\pL\p{^Lu}[\P{Han}-a]").unwrap(),
            r"\p{L}\P{Lu}[\P{Han}\-a]"
        );
        assert_eq!(
            translate(r"a\p{lu}b").unwrap_err(),
            r"invalid character class range: \p{lu}"
        );
        let unassigned = "\u{378}".as_bytes();
        for (pattern, matches) in [
            (r"\p{C}", false),
            (r"[^\pC]", true),
            (r"[x\p{Cs}]", false),
            (r"\P{Cs}", true),
        ] {
            let regex = compile(pattern.as_bytes(), RegexOptions::default(), false).unwrap();
            assert_eq!(regex.is_match(unassigned), matches, "{pattern}");
        }
        assert_eq!(re2_error("(abc", "(abc").as_deref(), Some("missing ): (abc"));
        assert_eq!(re2_error("[abc", "[abc").as_deref(), Some("missing ]: [abc"));
    }

    #[test]
    fn every_unicode_group_compiles() {
        assert!(UNICODE_GROUPS.is_sorted());
        for name in UNICODE_GROUPS {
            compile(
                format!(r"\p{{{name}}}").as_bytes(),
                RegexOptions::default(),
                false,
            )
            .unwrap();
        }
    }
}
