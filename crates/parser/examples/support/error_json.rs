//! Comparing an error's JSON (`Exception::ToJSON`) with a frozen C++ DuckDB 2.0.1 record.
//!
//! The JSON is `exception_type` and `exception_message`, then the extra info in the order of a
//! libc++ `unordered_map`; values may hold raw (non-UTF-8) bytes. DuckDB 2.0.1 adds the error's
//! source range (`"location":"[start,length]"`) next to `position`, which roastedDuck does not
//! produce yet (error source ranges, a known gap of the parser milestone): the comparison drops
//! it from the record and compares the extra info as a set.

/// A JSON string at the start of `rest`, without its quotes, and what follows it.
fn string(rest: &[u8]) -> Option<(&[u8], &[u8])> {
    let body = rest.strip_prefix(b"\"")?;
    let mut index = 0;
    while index < body.len() {
        match body[index] {
            b'\\' => index += 2,
            b'"' => return Some((&body[..index], &body[index + 1..])),
            _ => index += 1,
        }
    }
    None
}

/// The `"key":"value"` entries of a flat JSON object of strings, still escaped.
fn entries(json: &[u8]) -> Option<Vec<(&[u8], &[u8])>> {
    let inner = json.strip_prefix(b"{")?.strip_suffix(b"}")?;
    let mut result = Vec::new();
    let mut rest = inner;
    while !rest.is_empty() {
        let (key, after) = string(rest)?;
        let (value, after) = string(after.strip_prefix(b":")?)?;
        result.push((key, value));
        rest = match after.strip_prefix(b",") {
            Some(next) => next,
            None if after.is_empty() => after,
            None => return None,
        };
    }
    Some(result)
}

type Entry<'a> = (&'a [u8], &'a [u8]);

/// The extra info of an error's entries (after `exception_type` and `exception_message`),
/// sorted, without the source range if `drop_location`.
fn extra<'a>(entries: &[Entry<'a>], drop_location: bool) -> Vec<Entry<'a>> {
    let mut extra: Vec<_> = entries
        .iter()
        .skip(2)
        .filter(|(key, _)| !(drop_location && *key == b"location"))
        .copied()
        .collect();
    extra.sort_unstable();
    extra
}

/// Whether `actual` is the error of the C++ record `expected`, its source range aside.
pub fn matches(actual: &[u8], expected: &[u8]) -> bool {
    if actual == expected {
        return true;
    }
    let (Some(actual), Some(expected)) = (entries(actual), entries(expected)) else {
        return false;
    };
    actual.iter().take(2).eq(expected.iter().take(2)) && extra(&actual, false) == extra(&expected, true)
}
