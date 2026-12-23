//! The type of a column of Python objects, from a sample of them.

use super::items::{Items, Mask};
use crate::error::Result;
use crate::from_python::{Integer, Kind, decimal, declared_type, has_map_format};
use crate::numpy::dtype::{Dtype, Item};
use crate::python::string;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyFloat};
use roastedduck_common::ByteString;
use roastedduck_types::{LogicalType, LogicalTypeId as Id, TypeInfo};

/// The type of the column, or None when its objects have none in common that the engine knows.
/// `sample_size` rows are looked at; the ones between them are only looked at when no sampled row
/// holds a value.
pub fn analyze(
    py: Python<'_>,
    items: &Items,
    mask: Option<&Mask>,
    rows: usize,
    sample_size: usize,
) -> Result<Option<LogicalType>> {
    if sample_size == 0 {
        return Ok(None);
    }
    // SAFETY: a column of objects with that many rows.
    let cell = |row| unsafe {
        if mask.is_some_and(|mask| mask.is_masked(row)) {
            None
        } else {
            items.object(py, row)
        }
    };
    let increment = rows.checked_div(sample_size.min(rows)).unwrap_or(1);
    let sampled = (0..rows).step_by(increment).filter_map(cell);
    let Some(found) = common_type(sampled.map(Ok))? else {
        return Ok(None);
    };
    if found.id() != Id::SqlNull || increment == 1 {
        return Ok(Some(found));
    }
    for row in 0..rows {
        let Some(object) = cell(row) else { continue };
        if object.is_none()
            || object
                .cast_exact::<PyFloat>()
                .is_ok_and(|value| value.value().is_nan())
        {
            continue;
        }
        let kind = type_of(&object)?;
        if kind.as_ref().is_none_or(|kind| kind.id() != Id::SqlNull) {
            return Ok(kind);
        }
    }
    Ok(Some(found))
}

fn common_type<'py>(
    objects: impl Iterator<Item = PyResult<Bound<'py, PyAny>>>,
) -> Result<Option<LogicalType>> {
    let mut common = LogicalType::SQLNULL;
    for object in objects {
        let merged = type_of(&object?)?.and_then(|kind| merge(&common, &kind));
        let Some(merged) = merged else { return Ok(None) };
        common = merged;
    }
    Ok(Some(common))
}

fn empty_map() -> LogicalType {
    LogicalType::map(LogicalType::SQLNULL, LogicalType::SQLNULL)
}

/// The type of one object; None when it has none, or its parts have none in common.
fn type_of(object: &Bound<'_, PyAny>) -> Result<Option<LogicalType>> {
    let has_zone = || Ok::<_, crate::error::Failure>(!object.getattr("tzinfo")?.is_none());
    Ok(Some(match Kind::of(object)? {
        Kind::None => LogicalType::SQLNULL,
        Kind::Bool => LogicalType::BOOLEAN,
        Kind::Integer => return Ok(Integer::read(object)?.map(Integer::logical_type)),
        Kind::Float if object.extract::<f64>()?.is_nan() => LogicalType::SQLNULL,
        Kind::Float => LogicalType::DOUBLE,
        Kind::Decimal => decimal::type_of(object)?,
        Kind::Datetime if has_zone()? => LogicalType::TIMESTAMP_TZ,
        Kind::Datetime => LogicalType::TIMESTAMP,
        Kind::Time if has_zone()? => LogicalType::TIME_TZ,
        Kind::Time => LogicalType::TIME,
        Kind::Date => LogicalType::DATE,
        Kind::Timedelta => LogicalType::INTERVAL,
        Kind::String => LogicalType::VARCHAR,
        Kind::Uuid => LogicalType::UUID,
        Kind::ByteArray | Kind::MemoryView | Kind::Bytes => LogicalType::BLOB,
        Kind::Tuple | Kind::List => return Ok(common_type(object.try_iter()?)?.map(LogicalType::list)),
        Kind::Dict => return type_of_dict(object.cast()?),
        Kind::NdDatetime => return type_of(&object.call_method0("tolist")?),
        Kind::NdArray => {
            let dtype = Dtype::read(&object.getattr("dtype")?)?;
            let element = if dtype.item == Item::Object {
                let rows = (0..object.len()?).map(|index| object.get_item(index));
                common_type(rows)?
            } else {
                Some(dtype.logical_type())
            };
            return Ok(element.map(LogicalType::list));
        }
        Kind::Value => return Ok(Some(declared_type(object)?).filter(is_analyzed)),
        Kind::Other => return Ok(None),
    }))
}

fn type_of_dict(dict: &Bound<'_, PyDict>) -> Result<Option<LogicalType>> {
    if dict.is_empty() {
        return Ok(Some(empty_map()));
    }
    if has_map_format(dict)? {
        let (keys, values) = (dict.values().get_item(0)?, dict.values().get_item(1)?);
        if keys.is_none() || values.is_none() {
            return Ok(Some(empty_map()));
        }
        let key = common_type(keys.try_iter()?)?;
        let value = common_type(values.try_iter()?)?;
        return Ok(key.zip(value).map(|(key, value)| LogicalType::map(key, value)));
    }
    let mut fields = Vec::with_capacity(dict.len());
    for (key, value) in dict {
        let Some(kind) = type_of(&value)? else {
            return Ok(None);
        };
        // A MAP comes back from the engine as a dict whose keys need not be strings.
        fields.push((ByteString::from(string(&key.str()?)?), kind));
    }
    Ok(Some(LogicalType::struct_type(fields)))
}

/// Whether `type_of` gives such a type for plain Python values: `merge` has no rules for others.
fn is_analyzed(kind: &LogicalType) -> bool {
    if kind.alias().is_some() || kind.extension_info().is_some() {
        return false;
    }
    match kind.id() {
        Id::SqlNull
        | Id::Boolean
        | Id::TinyInt
        | Id::SmallInt
        | Id::Integer
        | Id::BigInt
        | Id::UTinyInt
        | Id::USmallInt
        | Id::UInteger
        | Id::UBigInt
        | Id::HugeInt
        | Id::UHugeInt
        | Id::Float
        | Id::Double
        | Id::Decimal
        | Id::Date
        | Id::Time
        | Id::TimeTz
        | Id::TimestampSec
        | Id::TimestampMs
        | Id::Timestamp
        | Id::TimestampNs
        | Id::TimestampTz
        | Id::Interval
        | Id::Uuid
        | Id::Blob => true,
        Id::Varchar => !matches!(kind.info(), Some(TypeInfo::String(info)) if !info.collation.is_empty()),
        Id::List => kind.child_type().is_some_and(is_analyzed),
        Id::Map => kind
            .map_key_value()
            .is_some_and(|(key, value)| is_analyzed(key) && is_analyzed(value)),
        Id::Struct => kind
            .struct_children()
            .is_some_and(|fields| fields.iter().all(|(_, field)| is_analyzed(field))),
        _ => false,
    }
}

fn is_nested(kind: &LogicalType) -> bool {
    matches!(kind.id(), Id::Struct | Id::List | Id::Map | Id::Tuple | Id::Array)
}

fn is_undecided(kind: &LogicalType) -> bool {
    matches!(kind.id(), Id::Invalid | Id::SqlNull | Id::Unknown | Id::Any)
}

/// Whether values of both types could go into one column.
fn are_compatible(left: &LogicalType, right: &LogicalType) -> bool {
    left.id() == right.id()
        || is_undecided(left)
        || is_undecided(right)
        || !(is_nested(left) || is_nested(right))
}

/// The type for a column that has values of both. Structs of other fields than each other become a
/// MAP, which the engine's own rules for a common type would not do.
fn merge(left: &LogicalType, right: &LogicalType) -> Option<LogicalType> {
    if left.id() == Id::SqlNull {
        return Some(right.clone());
    }
    if is_nested(left) && right.id() == Id::SqlNull {
        return Some(left.clone());
    }
    match (left.id(), right.id()) {
        (Id::List, Id::List) => Some(LogicalType::list(merge(left.child_type()?, right.child_type()?)?)),
        (Id::Struct, Id::Struct) => {
            let (left, right) = (left.struct_children()?, right.struct_children()?);
            let same_fields = left.len() == right.len()
                && left.iter().zip(right).all(|((name, kind), (other_name, other))| {
                    name.eq_ignore_ascii_case(other_name) && are_compatible(kind, other)
                });
            if same_fields {
                let fields = left.iter().zip(right);
                let merged: Option<_> = fields
                    .map(|((name, kind), (_, other))| Some((name.clone(), merge(kind, other)?)))
                    .collect();
                return Some(LogicalType::struct_type(merged?));
            }
            map_of_fields(merge_fields(LogicalType::SQLNULL, left)?, right)
        }
        (Id::Struct, Id::Map) => map_of_fields(right.map_key_value()?.1.clone(), left.struct_children()?),
        (Id::Map, Id::Struct) => map_of_fields(left.map_key_value()?.1.clone(), right.struct_children()?),
        (Id::Map, Id::Map) => {
            let ((key, value), (other_key, other_value)) = (left.map_key_value()?, right.map_key_value()?);
            Some(LogicalType::map(
                merge(key, other_key)?,
                merge(value, other_value)?,
            ))
        }
        (Id::List | Id::Struct | Id::Map, _) => None,
        _ => are_compatible(left, right).then(|| LogicalType::force_max_logical_type(left, right)),
    }
}

fn merge_fields(value: LogicalType, fields: &[(ByteString, LogicalType)]) -> Option<LogicalType> {
    fields
        .iter()
        .try_fold(value, |value, (_, field)| merge(&value, field))
}

fn map_of_fields(value: LogicalType, fields: &[(ByteString, LogicalType)]) -> Option<LogicalType> {
    Some(LogicalType::map(
        LogicalType::VARCHAR,
        merge_fields(value, fields)?,
    ))
}
