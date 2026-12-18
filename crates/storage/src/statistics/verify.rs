//! DuckDB 2.0.1's statistics verification (`BaseStatistics::Verify` with
//! `NumericStats::Verify`, `StringStats::Verify`, `ListStats::Verify`,
//! `StructStats::Verify` and `ArrayStats::Verify`): every value of a vector lies within
//! the statistics the optimizer derived for the expression that produced it. Under
//! `debug_verify_stats` the expression executor runs it on every expression result.

use std::cmp::Ordering;

use roastedduck_common::{Error, Result};
use roastedduck_types::{LogicalTypeId, Value, Vector};

use super::{BaseStatistics, StatsData, compare_string_stats};

fn mismatch(message: &str, stats: &BaseStatistics) -> Error {
    Error::internal(format!(
        "Statistics mismatch: {message}.\nStatistics: {}",
        String::from_utf8_lossy(stats.to_bytes().as_bytes())
    ))
}

impl BaseStatistics {
    /// `BaseStatistics::ResetAdditiveStatistics`: totals over the rows (a string column's
    /// total length) no longer hold once an operator may emit a row more than once.
    pub fn reset_additive_statistics(&mut self) {
        if let Some(string) = self.string_mut() {
            string.has_total_string_length = false;
        } else if let Some(child) = self.child_mut() {
            child.reset_additive_statistics();
        } else if let Some(children) = self.struct_children_mut() {
            for child in children {
                child.reset_additive_statistics();
            }
        }
    }

    /// `BaseStatistics::Verify(vector, count)`: the first `count` rows of `vector`.
    pub fn verify(&self, vector: &Vector, count: usize) -> Result<()> {
        let values: Vec<Value> = (0..count).map(|row| vector.get_value(row)).collect();
        self.verify_values(&values)
    }

    /// The verification of one vector's values; nested statistics verify the values of
    /// their child vectors.
    fn verify_values(&self, values: &[Value]) -> Result<()> {
        match self.data() {
            StatsData::Numeric(numeric) => {
                for value in values.iter().filter(|value| !value.is_null()) {
                    let Some(number) = super::NumericValue::from_value(value) else {
                        continue;
                    };
                    if let Some(min) = numeric.min
                        && numeric.has_min_max()
                        && number.compare(min) == Some(Ordering::Less)
                    {
                        return Err(mismatch("value is smaller than min", self));
                    }
                    if let Some(max) = numeric.max
                        && numeric.has_min_max()
                        && number.compare(max) == Some(Ordering::Greater)
                    {
                        return Err(mismatch("value is bigger than max", self));
                    }
                }
            }
            StatsData::String(string) => {
                let mut length_in_vector = 0u64;
                for value in values.iter().filter(|value| !value.is_null()) {
                    let Some(bytes) = value.as_bytes() else {
                        continue;
                    };
                    let length = bytes.len() as u64;
                    if string.has_max_string_length && length > u64::from(string.max_string_length) {
                        return Err(mismatch("string value exceeds maximum string length", self));
                    }
                    if string.has_min_string_length
                        && string.min_string_length != u32::MAX
                        && length < u64::from(string.min_string_length)
                    {
                        return Err(mismatch("string value exceeds minimum string length", self));
                    }
                    if self.logical_type().id() == LogicalTypeId::Varchar && !string.has_unicode && !bytes.is_ascii() {
                        if std::str::from_utf8(bytes).is_ok() {
                            return Err(mismatch(
                                "string value contains unicode, but statistics says it shouldn't",
                                self,
                            ));
                        }
                        return Err(Error::internal("Invalid unicode detected in vector"));
                    }
                    if let Some(min) = string.min()
                        && compare_string_stats(bytes, min, string.min_type()) == Ordering::Less
                    {
                        return Err(mismatch("value is smaller than min", self));
                    }
                    if let Some(max) = string.max()
                        && compare_string_stats(bytes, max, string.max_type()) == Ordering::Greater
                    {
                        return Err(mismatch("value is bigger than max", self));
                    }
                    length_in_vector += length;
                }
                // Not exhaustive, but better than nothing.
                if string.has_total_string_length && length_in_vector > string.total_string_length {
                    return Err(Error::internal(
                        "Statistics mismatch: string length in vector exceeds total string length reported in stats",
                    ));
                }
            }
            _ => {
                if let Some(child) = self.child() {
                    // LIST and ARRAY: the entries of every list.
                    let entries: Vec<Value> = values
                        .iter()
                        .filter(|value| !value.is_null())
                        .filter_map(Value::children)
                        .flat_map(|children| children.iter().cloned())
                        .collect();
                    child.verify_values(&entries)?;
                } else if let Some(children) = self.struct_children() {
                    for (index, child) in children.iter().enumerate() {
                        let fields: Vec<Value> = values
                            .iter()
                            .filter(|value| !value.is_null())
                            .filter_map(|value| value.children().and_then(|fields| fields.get(index)).cloned())
                            .collect();
                        child.verify_values(&fields)?;
                    }
                }
            }
        }
        if self.can_have_null() && self.can_have_no_null() {
            // nothing to verify
            return Ok(());
        }
        for value in values {
            if !value.is_null() && !self.can_have_no_null() {
                return Err(Error::internal(
                    "Statistics mismatch: vector labeled as having only NULL values, but vector contains valid values",
                ));
            }
            if value.is_null() && !self.can_have_null() {
                return Err(Error::internal(
                    "Statistics mismatch: vector labeled as not having NULL values, but vector contains null values",
                ));
            }
        }
        Ok(())
    }
}
