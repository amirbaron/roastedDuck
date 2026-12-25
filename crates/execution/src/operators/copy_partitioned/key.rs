//! The values of a partition (DuckDB's `vector<Value>` keys with `VectorOfValuesEquality`
//! and `VectorOfValuesLess`).

use std::cmp::Ordering;

use roastedduck_common::{ByteString, Result};
use roastedduck_types::{Value, Vector};

/// The values of a partition, compared by their text with NULLs equal (`VectorOfValuesEquality`).
#[derive(Clone, Debug)]
pub(super) struct PartitionKey {
    text: Vec<Option<ByteString>>,
    pub(super) values: Vec<Value>,
}

impl PartitionKey {
    pub(super) fn new(values: Vec<Value>) -> Result<Self> {
        let text = values
            .iter()
            .map(|value| {
                if value.is_null() {
                    Ok(None)
                } else {
                    value.to_varchar_bytes().map(Some)
                }
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { text, values })
    }

    /// `VectorOfValuesLess` (`DistinctLessThan`: NULL after every value).
    pub(super) fn compare(&self, other: &Self) -> Result<Ordering> {
        for (left, right) in self.values.iter().zip(&other.values) {
            let (lhs, rhs) = (Vector::constant(left)?, Vector::constant(right)?);
            let ordering = roastedduck_row::compare_values(&lhs, 0, &rhs, 0)?;
            if ordering.is_ne() {
                return Ok(ordering);
            }
        }
        Ok(self.values.len().cmp(&other.values.len()))
    }
}

impl PartialEq for PartitionKey {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl Eq for PartitionKey {}

impl std::hash::Hash for PartitionKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.text.hash(state);
    }
}

/// Sorts partitions by their values, keeping the order of what belongs to the same one.
pub(super) fn sort_partitions<T>(partitions: &mut [T], key: impl Fn(&T) -> &PartitionKey) -> Result<()> {
    let mut failure = None;
    partitions.sort_by(|left, right| {
        key(left).compare(key(right)).unwrap_or_else(|error| {
            failure.get_or_insert(error);
            Ordering::Equal
        })
    });
    failure.map_or(Ok(()), Err)
}
