//! The `column_statistics` option: statistics the caller gives for columns of the scan, in
//! the shape and with the column paths that COPY `RETURN_STATS` reports them in.

use std::collections::HashMap;

use roastedduck_common::{ByteString, Error, Result, byte_format};
use roastedduck_function::cast::{CastFunctionSet, ValueCast};
use roastedduck_storage::statistics::{BaseStatistics, NumericValue, StatsData};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

/// The value of the option as the map DuckDB keeps (`MultiFileOptions::SetColumnStatistics`).
pub(super) fn parse(value: &Value) -> Result<Value> {
    if value.is_null() {
        return Ok(Value::default());
    }
    let string = LogicalType::VARCHAR;
    let target = LogicalType::map(string.clone(), LogicalType::map(string.clone(), string));
    value.try_cast(&target).map_err(|_| {
        Error::invalid_input(byte_format!(
            "\"column_statistics\" must be a MAP of column name to a MAP of statistic name ('min', 'max', \
             'count', 'null_count', 'distinct_count') to its value, but '{}' was provided",
            value.logical_type()
        ))
    })
}

fn column_path(key: &str) -> Result<Vec<String>> {
    if !key.contains('"') {
        return Ok(vec![key.to_owned()]);
    }
    let mut chars = key.chars().peekable();
    let mut result = Vec::new();
    while chars.peek().is_some() {
        if chars.next() != Some('"') {
            return Err(Error::invalid_input(format!(
                "column_statistics: key '{key}' is not a quoted column path (\"column\".\"field\")"
            )));
        }
        let mut field = String::new();
        loop {
            match chars.next() {
                Some('"') if chars.peek() == Some(&'"') => {
                    chars.next();
                    field.push('"');
                }
                Some('"') => break,
                Some(ch) => field.push(ch),
                None => {
                    return Err(Error::invalid_input(format!(
                        "column_statistics: key '{key}' has an unterminated quote"
                    )));
                }
            }
        }
        result.push(field);
        if let Some(ch) = chars.next()
            && ch != '.'
        {
            return Err(Error::invalid_input(format!(
                "column_statistics: key '{key}' has '{ch}' where a '.' or the end was expected"
            )));
        }
    }
    Ok(result)
}

fn descend<'a>(mut node: &'a mut BaseStatistics, path: &[String]) -> Option<&'a mut BaseStatistics> {
    for part in path {
        node = match node.logical_type().id() {
            LogicalTypeId::Struct => {
                let index = node
                    .logical_type()
                    .struct_children()?
                    .iter()
                    .position(|(name, _)| name.eq_ignore_ascii_case(part))?;
                node.struct_children_mut()?.get_mut(index)?
            }
            LogicalTypeId::List | LogicalTypeId::Array if part == "element" => {
                let (StatsData::List(child) | StatsData::Array(child)) = node.data_mut() else {
                    return None;
                };
                child
            }
            LogicalTypeId::Map => {
                let index = match part.as_str() {
                    "key" => 0,
                    "value" => 1,
                    _ => return None,
                };
                let StatsData::List(child) = node.data_mut() else {
                    return None;
                };
                child.struct_children_mut()?.get_mut(index)?
            }
            _ => return None,
        };
    }
    Some(node)
}

fn entries(map: &Value) -> impl Iterator<Item = (&str, &Value)> {
    map.children().unwrap_or_default().iter().filter_map(|entry| {
        let [name, value] = entry.children()? else {
            return None;
        };
        if value.is_null() {
            return None;
        }
        Some((name.as_str()?, value))
    })
}

fn apply(stats: &mut BaseStatistics, given: &Value, key: &str, casts: &CastFunctionSet) -> Result<()> {
    let (mut min, mut max, mut count, mut nulls, mut distinct) = (None, None, None, None, None);
    for (name, value) in entries(given) {
        let name = name.to_ascii_lowercase();
        match name.as_str() {
            "min" => min = Some(value),
            "max" => max = Some(value),
            "count" | "null_count" | "distinct_count" => {
                let parsed = value
                    .try_cast_as(casts, &LogicalType::UBIGINT, false)
                    .ok()
                    .and_then(|v| v.as_u64())
                    .ok_or_else(|| {
                        Error::invalid_input(format!(
                            "column_statistics: '{name}' of '{key}' must be a count, got '{}'",
                            value.as_str().unwrap_or_default()
                        ))
                    })?;
                match name.as_str() {
                    "count" => count = Some(parsed),
                    "null_count" => nulls = Some(parsed),
                    _ => distinct = Some(parsed),
                }
            }
            _ => {}
        }
    }
    let has_values = !matches!((count,nulls),(Some(n),Some(m)) if m>=n);
    if let Some(n) = nulls {
        stats.set_validity(n > 0, has_values);
    }
    if has_values
        && let (Some(min), Some(max)) = (min, max)
        && stats.numeric().is_some()
    {
        // `Value::CastAs`
        let cast = |bound: &Value| {
            bound
                .try_cast_as(casts, stats.logical_type(), true)
                .map_err(|error| {
                    Error::invalid_input(roastedduck_common::byte_format!(
                        "Failed to cast value: {}",
                        error.raw_message()
                    ))
                })
        };
        let (min, max) = (cast(min)?, cast(max)?);
        if let Some(numeric) = stats.numeric_mut() {
            numeric.min = NumericValue::from_value(&min);
            numeric.max = NumericValue::from_value(&max);
        }
    }
    if let Some(count) = distinct.filter(|&n| n > 0) {
        stats.set_distinct_count(count);
    }
    Ok(())
}

/// The statistics `given` holds for each column of the scan, by its index
/// (`VerifyColumnStatistics` and `GetColumnStatistics`). A scan binds them once its columns are
/// known, so that a key naming none of them fails there.
pub fn bind_column_statistics(
    names: &[ByteString],
    types: &[LogicalType],
    given: &Value,
    casts: &CastFunctionSet,
) -> Result<HashMap<usize, BaseStatistics>> {
    let mut result = HashMap::new();
    for (key, value) in entries(given) {
        let path = column_path(key)?;
        let i = names
            .iter()
            .position(|name| name.eq_ignore_ascii_case(&path[0]))
            .ok_or_else(|| {
                Error::invalid_input(format!("column_statistics: '{key}' names no column of the scan"))
            })?;
        let root = result
            .entry(i)
            .or_insert_with(|| BaseStatistics::create_unknown(types[i].clone()));
        let node = descend(root, &path[1..]).ok_or_else(|| {
            Error::invalid_input(byte_format!(
                "column_statistics: '{key}' names no part of column \"{}\" of type {}",
                names[i],
                types[i]
            ))
        })?;
        apply(node, value, key, casts)?;
    }
    Ok(result)
}
