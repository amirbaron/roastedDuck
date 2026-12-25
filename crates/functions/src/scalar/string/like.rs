//! `LIKE` (`~~`), `NOT LIKE` (`!~~`), `ILIKE` (`~~*`), `NOT ILIKE` (`!~~*`), `GLOB`
//! (`~~~`) and the `*_escape` variants (DuckDB's `like.cpp`).

use std::sync::Arc;

use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::{
    BindInput, CollationHandling, FunctionData, FunctionState, ScalarFunction, ScalarFunctionSet,
};
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, TypeInfo, Vector};

use crate::scalar::executor::{Str, binary, str_at, ternary, unary};
use crate::scalar::string::caseconvert::case_convert;
use crate::scalar::string::contains::Searcher;

/// Whether `byte` starts a UTF-8 character.
#[inline]
fn is_character(byte: u8) -> bool {
    byte & 0xc0 != 0x80
}

/// 2.0.1's `GlobCharacter`: the code point of the UTF-8 character at `pos` and its length
/// in bytes (`Utf8Proc::UTF8ToCodepoint`); a byte that does not start a sequence that fits
/// is a character of its own.
pub(crate) fn glob_character(data: &[u8], pos: usize) -> (i32, usize) {
    let lead = data[pos];
    let needed = match lead {
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        // ASCII, or not the start of a sequence
        _ => return (i32::from(lead), 1),
    };
    if data.len() - pos < needed {
        return (i32::from(lead), 1);
    }
    let byte = |i: usize| i32::from(data[pos + i]);
    let codepoint = match needed {
        2 => (byte(0) - 192) * 64 + (byte(1) - 128),
        3 => (byte(0) - 224) * 4096 + (byte(1) - 128) * 64 + (byte(2) - 128),
        _ => (byte(0) - 240) * 262_144 + (byte(1) - 128) * 4096 + (byte(2) - 128) * 64 + (byte(3) - 128),
    };
    (codepoint, needed)
}

/// 2.0.1's `GlobMatchesBracket`: whether the character `s` matches the bracket expression
/// that starts at `pidx` (just after `[`), which is advanced past its `]`; `None` if the
/// bracket is not closed (an invalid pattern, which matches nothing).
fn glob_matches_bracket(s: i32, pattern: &[u8], pidx: &mut usize) -> Option<bool> {
    let plen = pattern.len();
    if *pidx == plen {
        return None;
    }
    // `!` inverts the bracket
    let invert = pattern[*pidx] == b'!';
    if invert {
        *pidx += 1;
    }
    let mut found_match = invert;
    let start_pos = *pidx;
    while *pidx < plen {
        let (p, p_len) = glob_character(pattern, *pidx);
        // a `]` right at the start is matched literally, otherwise it ends the bracket
        if p == i32::from(b']') && *pidx > start_pos {
            *pidx += 1;
            return Some(found_match);
        }
        if *pidx + p_len >= plen {
            break;
        }
        let matches = if pattern[*pidx + p_len] == b'-'
            && *pidx + p_len + 1 < plen
            && pattern[*pidx + p_len + 1] != b']'
        {
            // a range; a trailing `-` is a literal character
            let (next, next_len) = glob_character(pattern, *pidx + p_len + 1);
            *pidx += p_len + 1 + next_len;
            s >= p && s <= next
        } else {
            *pidx += p_len;
            p == s
        };
        if found_match == invert && matches {
            found_match = !invert;
        }
    }
    None
}

/// DuckDB 2.0.1's `Glob`: `*`, `?` (one UTF-8 character), `[...]` (with `!` negation and
/// ranges, over code points) and `\` escapes; `*` backtracks iteratively.
pub(crate) fn glob(string: &[u8], pattern: &[u8]) -> bool {
    let (slen, plen) = (string.len(), pattern.len());
    let (mut sidx, mut pidx) = (0, 0);
    let (mut star_pidx, mut star_sidx, mut has_star) = (0, 0, false);
    while sidx < slen {
        let mut matched = false;
        let mut next_pidx = pidx;
        // the number of bytes of the string that a match consumes
        let mut match_len = 1;
        if pidx < plen {
            let p = pattern[pidx];
            match p {
                b'*' => {
                    pidx += 1;
                    while pidx < plen && pattern[pidx] == b'*' {
                        pidx += 1;
                    }
                    if pidx == plen {
                        return true;
                    }
                    has_star = true;
                    star_pidx = pidx;
                    star_sidx = sidx;
                    continue;
                }
                b'?' => {
                    match_len = glob_character(string, sidx).1;
                    matched = true;
                    next_pidx = pidx + 1;
                }
                b'[' => {
                    next_pidx = pidx + 1;
                    let (character, len) = glob_character(string, sidx);
                    match_len = len;
                    let Some(found) = glob_matches_bracket(character, pattern, &mut next_pidx) else {
                        return false;
                    };
                    matched = found;
                }
                b'\\' => {
                    pidx += 1;
                    if pidx == plen {
                        return false;
                    }
                    matched = string[sidx] == pattern[pidx];
                    next_pidx = pidx + 1;
                }
                _ => {
                    matched = string[sidx] == p;
                    next_pidx = pidx + 1;
                }
            }
        }
        if matched {
            sidx += match_len;
            pidx = next_pidx;
            continue;
        }
        if !has_star {
            return false;
        }
        // backtrack: the last `*` consumes one more character
        star_sidx += glob_character(string, star_sidx).1;
        sidx = star_sidx;
        pidx = star_pidx;
    }
    while pidx < plen && pattern[pidx] == b'*' {
        pidx += 1;
    }
    pidx == plen
}

fn syntax_error(message: &str) -> Error {
    Error::new(ErrorKind::Syntax, message.to_owned())
}

/// DuckDB 2.0.1's `TemplatedLikeOperator` with the standard character reader: `%` matches
/// any sequence, `_` one character, and `escape` (if any; an empty escape string is none)
/// quotes the next pattern byte. A mismatch after a `%` retries one byte further on.
pub(crate) fn like(string: &[u8], pattern: &[u8], escape: Option<u8>) -> Result<bool> {
    let (slen, plen) = (string.len(), pattern.len());
    let (mut sidx, mut pidx) = (0, 0);
    // the position right after the last `%`, to retry the match one character further on
    let (mut has_percentage, mut retry_pidx, mut retry_sidx) = (false, 0, 0);
    while sidx < slen {
        if pidx < plen {
            let p = pattern[pidx];
            let s = string[sidx];
            if Some(p) == escape {
                if pidx + 1 == plen {
                    return Err(syntax_error("Like pattern must not end with escape character!"));
                }
                if pattern[pidx + 1] == s {
                    pidx += 2;
                    sidx += 1;
                    continue;
                }
            } else if p == b'_' {
                pidx += 1;
                sidx += 1;
                while sidx < slen && !is_character(string[sidx]) {
                    sidx += 1;
                }
                continue;
            } else if p == b'%' {
                pidx += 1;
                while pidx < plen && pattern[pidx] == b'%' {
                    pidx += 1;
                }
                if pidx == plen {
                    return Ok(true);
                }
                has_percentage = true;
                retry_pidx = pidx;
                retry_sidx = sidx;
                continue;
            } else if p == s {
                pidx += 1;
                sidx += 1;
                continue;
            }
        }
        if !has_percentage {
            return Ok(false);
        }
        pidx = retry_pidx;
        retry_sidx += 1;
        sidx = retry_sidx;
    }
    // a trailing `%` only matches an empty suffix when it is not escaped
    while pidx < plen {
        if Some(pattern[pidx]) == escape {
            if pidx + 1 == plen {
                return Err(syntax_error("Like pattern must not end with escape character!"));
            }
            // the escape sequence needs a character to match against, and there is none left
            break;
        }
        if pattern[pidx] != b'%' {
            break;
        }
        pidx += 1;
    }
    Ok(pidx == plen && sidx == slen)
}

/// `ILIKE … ESCAPE`: `LIKE` on the lowercased string and pattern (2.0.1's
/// `ILikeOperatorFunctionInternal`); the escape character is lowercased with the pattern.
fn ilike(string: &[u8], pattern: &[u8], escape: Option<u8>) -> Result<bool> {
    let mut lower_string = Vec::with_capacity(string.len());
    case_convert(string, false, &mut lower_string);
    let mut lower_pattern = Vec::with_capacity(pattern.len());
    case_convert(pattern, false, &mut lower_pattern);
    like(
        &lower_string,
        &lower_pattern,
        escape.map(|escape| escape.to_ascii_lowercase()),
    )
}

/// Appends the lowercase form of a string.
type Lowercase = fn(&[u8], &mut Vec<u8>);

fn lowercase(string: &[u8], out: &mut Vec<u8>) {
    case_convert(string, false, out);
}

/// [`lowercase`] of a string without unicode, and of the pattern it is compared with
/// (`ILikeOperatorASCII`).
fn lowercase_ascii(string: &[u8], out: &mut Vec<u8>) {
    out.extend(string.iter().map(u8::to_ascii_lowercase));
}

/// `ILIKE` without an escape (`ILikeFunction`). A constant pattern is lowercased and searched
/// for like the constant pattern of `LIKE`.
fn ilike_kernel(
    lowercase: Lowercase,
    invert: bool,
) -> impl Fn(&DataChunk, &mut FunctionState, &mut Vector) -> Result<()> + Send + Sync + 'static {
    move |args, _, result| {
        let mut lower_string = Vec::new();
        let mut lower_pattern = Vec::new();
        if args.column(1).is_constant()
            && let Some(pattern) = str_at(args.column(1), 0)
        {
            lowercase(pattern, &mut lower_pattern);
            let matcher = LikeMatcher::new(&lower_pattern);
            let strings = DataChunk::new(vec![args.column(0).clone()], args.len());
            return unary::<Str, bool>(&strings, result, |string, out| {
                lower_string.clear();
                lowercase(string, &mut lower_string);
                let matches = match &matcher {
                    Some(matcher) => matcher.matches(&lower_string),
                    None => like(&lower_string, &lower_pattern, None)?,
                };
                *out = matches != invert;
                Ok(true)
            });
        }
        binary::<Str, Str, bool>(args, result, |string, pattern, out| {
            lower_string.clear();
            lowercase(string, &mut lower_string);
            lower_pattern.clear();
            lowercase(pattern, &mut lower_pattern);
            *out = like(&lower_string, &lower_pattern, None)? != invert;
            Ok(true)
        })
    }
}

fn ilike_set(name: &str, invert: bool) -> ScalarFunctionSet {
    single(
        ScalarFunction::new(
            name,
            vec![LogicalType::VARCHAR, LogicalType::VARCHAR],
            LogicalType::BOOLEAN,
            ilike_kernel(lowercase, invert),
        )
        .with_ascii_kernel(ilike_kernel(lowercase_ascii, invert)),
    )
}

/// A constant pattern made only of literal segments and `%` (DuckDB's `LikeMatcher`).
#[derive(Debug)]
struct LikeMatcher {
    /// Built once instead of per row.
    segments: Vec<Searcher>,
    has_start_percentage: bool,
    has_end_percentage: bool,
}

impl FunctionData for LikeMatcher {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl LikeMatcher {
    /// DuckDB's `CreateLikeMatcher`: `None` if the pattern has `_` or NUL (the default
    /// escape) or no literal segment.
    fn new(pattern: &[u8]) -> Option<Self> {
        let mut segments = Vec::new();
        let mut last_non_pattern = 0;
        let mut has_start_percentage = false;
        let mut has_end_percentage = false;
        for (i, &c) in pattern.iter().enumerate() {
            if c == 0 || c == b'%' || c == b'_' {
                if i > last_non_pattern {
                    segments.push(Searcher::new(&pattern[last_non_pattern..i]));
                }
                last_non_pattern = i + 1;
                if c != b'%' {
                    return None;
                }
                if i == 0 {
                    has_start_percentage = true;
                }
                if i + 1 == pattern.len() {
                    has_end_percentage = true;
                }
            }
        }
        if last_non_pattern < pattern.len() {
            segments.push(Searcher::new(&pattern[last_non_pattern..]));
        }
        (!segments.is_empty()).then_some(Self {
            segments,
            has_start_percentage,
            has_end_percentage,
        })
    }

    fn matches(&self, string: &[u8]) -> bool {
        let mut rest = string;
        let mut index = 0;
        let last = self.segments.len() - 1;
        if !self.has_start_percentage {
            let first = self.segments[0].needle();
            if !rest.starts_with(first) {
                return false;
            }
            rest = &rest[first.len()..];
            index = 1;
            if self.segments.len() == 1 {
                return self.has_end_percentage || rest.is_empty();
            }
        }
        while index < last {
            let segment = &self.segments[index];
            let Some(offset) = segment.find(rest) else {
                return false;
            };
            rest = &rest[offset + segment.needle().len()..];
            index += 1;
        }
        let segment = &self.segments[last];
        if self.has_end_percentage {
            segment.find(rest).is_some()
        } else {
            rest.ends_with(segment.needle())
        }
    }
}

/// DuckDB's `LikeBindFunction`: a constant pattern becomes a matcher.
fn bind_like(
    invert: bool,
) -> impl Fn(&mut ScalarFunction, &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> {
    move |function, input| {
        // Collated arguments are rewritten after the bind, so the pattern is not final.
        let collated = input.argument_types.iter().any(|ty| {
            ty.id() == LogicalTypeId::Varchar
                && matches!(ty.info(), Some(TypeInfo::String(info)) if !info.collation.is_empty())
        });
        if collated {
            return Ok(None);
        }
        let Some(Some(pattern)) = input.constants.get(1) else {
            return Ok(None);
        };
        if pattern.is_null() {
            return Ok(None);
        }
        let Some(matcher) = LikeMatcher::new(crate::values::as_text(pattern)?.as_bytes()) else {
            return Ok(None);
        };
        let matcher = Arc::new(matcher);
        let data: Arc<dyn FunctionData> = Arc::clone(&matcher) as Arc<dyn FunctionData>;
        function.kernel = Arc::new(move |args, _, result| {
            let strings = DataChunk::new(vec![args.column(0).clone()], args.len());
            unary::<Str, bool>(&strings, result, |string, out| {
                *out = matcher.matches(string) != invert;
                Ok(true)
            })
        });
        Ok(Some(data))
    }
}

type Matcher = fn(&[u8], &[u8], Option<u8>) -> Result<bool>;

fn binary_like(name: &str, op: Matcher, invert: bool) -> ScalarFunction {
    ScalarFunction::new(
        name,
        vec![LogicalType::VARCHAR, LogicalType::VARCHAR],
        LogicalType::BOOLEAN,
        move |args, _, result| {
            binary::<Str, Str, bool>(args, result, |string, pattern, out| {
                *out = op(string, pattern, None)? != invert;
                Ok(true)
            })
        },
    )
}

/// DuckDB's `GetEscapeChar`; 2.0.1 matches without an escape when the string is empty.
fn escape_char(escape: &[u8]) -> Result<Option<u8>> {
    match escape {
        [] => Ok(None),
        [c] => Ok(Some(*c)),
        _ => Err(syntax_error(
            "Invalid escape string. Escape string must be empty or one character.",
        )),
    }
}

fn escape_like(name: &str, op: Matcher, invert: bool) -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new(name);
    set.add(ScalarFunction::new(
        name,
        vec![LogicalType::VARCHAR, LogicalType::VARCHAR, LogicalType::VARCHAR],
        LogicalType::BOOLEAN,
        move |args, _, result| {
            ternary::<Str, Str, Str, bool>(args, result, |string, pattern, escape, out| {
                *out = op(string, pattern, escape_char(escape)?)? != invert;
                Ok(true)
            })
        },
    ));
    set
}

fn single(function: ScalarFunction) -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new(function.name.clone());
    set.add(function);
    set
}

/// Every LIKE/GLOB function set; all apply the combinable collations of their arguments.
pub fn like_functions() -> Vec<ScalarFunctionSet> {
    let mut sets = vec![
        single(binary_like("~~", like, false).with_bind(bind_like(false))),
        single(binary_like("!~~", like, true).with_bind(bind_like(true))),
        single(binary_like(
            "~~~",
            |string, pattern, _| Ok(glob(string, pattern)),
            false,
        )),
        ilike_set("~~*", false),
        ilike_set("!~~*", true),
        escape_like("like_escape", like, false).fallible(),
        escape_like("not_like_escape", like, true).fallible(),
        escape_like("ilike_escape", ilike, false).fallible(),
        escape_like("not_ilike_escape", ilike, true).fallible(),
    ];
    for function in sets.iter_mut().flat_map(|set| set.functions.iter_mut()) {
        function.collation_handling = CollationHandling::PushCombinableCollations;
    }
    sets
}
