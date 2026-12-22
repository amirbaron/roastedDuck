//! The validity rules of MAP keys (DuckDB's `MapVector::CheckMapValidity`): within one map,
//! keys are not NULL and distinct under SQL equality.

use std::cmp::Ordering;

use roastedduck_common::{Error, Result};
use roastedduck_types::{ListEntry, ValidityMask, Value, Vector};

use super::CastParameters;

pub(super) const NULL_KEY: &str = "Map keys can not be NULL.";
pub(super) const DUPLICATE_KEY: &str = "Map keys must be unique.";

/// Why the keys of one map are invalid, or `None` if they are valid. `scratch` is reused
/// between maps.
fn invalid_reason(keys: &Vector, entry: ListEntry, scratch: &mut Vec<Value>) -> Option<&'static str> {
    // The first violation in entry order wins, so a NULL key only counts if the keys before
    // it are distinct.
    scratch.clear();
    let mut null_key = false;
    for row in entry.range() {
        if keys.is_null(row) {
            null_key = true;
            break;
        }
        scratch.push(keys.get_value(row));
    }
    // SQL equality, unlike the structural equality of `Value`, treats both signs of zero and
    // equal intervals in different units as one key.
    scratch.sort_unstable_by(|a, b| a.compare_not_distinct(b).unwrap_or(Ordering::Equal));
    let duplicate = scratch
        .windows(2)
        .any(|pair| pair[0].compare_not_distinct(&pair[1]) == Some(Ordering::Equal));
    if duplicate {
        Some(DUPLICATE_KEY)
    } else {
        null_key.then_some(NULL_KEY)
    }
}

/// Checks the keys of every valid row of a converted MAP. A plain cast fails on the first
/// invalid map; `TRY_CAST` makes the invalid maps NULL and returns `false`.
pub(super) fn verify(
    keys: &Vector,
    entries: &[ListEntry],
    validity: &mut ValidityMask,
    params: &mut CastParameters,
) -> Result<bool> {
    let mut all_valid = true;
    let mut scratch = Vec::new();
    for (row, &entry) in entries.iter().enumerate() {
        if !validity.is_valid(row) {
            continue;
        }
        let Some(reason) = invalid_reason(keys, entry, &mut scratch) else {
            continue;
        };
        if !params.is_try_cast() {
            return Err(Error::invalid_input(reason));
        }
        params.assign_error(reason.to_owned())?;
        validity.set_invalid(row, entries.len());
        all_valid = false;
    }
    Ok(all_valid)
}
