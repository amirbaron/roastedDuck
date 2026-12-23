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

/// Checks the keys of every valid row of a MAP that something else than a cast built.
pub fn check_map_keys(keys: &Vector, entries: &[ListEntry], validity: &ValidityMask) -> Result<()> {
    let mut scratch = Vec::new();
    for (row, &entry) in entries.iter().enumerate() {
        if validity.is_valid(row)
            && let Some(reason) = invalid_reason(keys, entry, &mut scratch)
        {
            return Err(Error::invalid_input(reason));
        }
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use roastedduck_types::LogicalType;

    #[test]
    fn only_the_keys_of_valid_maps_are_checked() -> Result<()> {
        let mut keys = Vector::flat(LogicalType::INTEGER, 5);
        for (row, key) in [Some(1), Some(2), None, Some(3), Some(3)].into_iter().enumerate() {
            keys.set_value(
                row,
                &key.map_or_else(|| Value::null(LogicalType::INTEGER), Value::integer),
            )?;
        }
        let entry = |offset, length| ListEntry { offset, length };
        let mut validity = ValidityMask::all_valid();
        assert!(check_map_keys(&keys, &[entry(0, 2), entry(3, 1)], &validity).is_ok());
        let entries = [entry(0, 2), entry(2, 1), entry(3, 2)];
        let null = check_map_keys(&keys, &entries, &validity).unwrap_err();
        assert!(null.to_string().contains("NULL"));
        validity.set_invalid(1, entries.len());
        let duplicate = check_map_keys(&keys, &entries, &validity).unwrap_err();
        assert!(duplicate.to_string().contains("unique"));
        validity.set_invalid(2, entries.len());
        assert!(check_map_keys(&keys, &entries, &validity).is_ok());
        Ok(())
    }
}
