//! The arguments and the results of the functions as DuckDB's `VARCHAR` and `MAP` values.

use std::collections::HashSet;

use roastedduck_common::{Error, Result};
use roastedduck_function::TableFunctionBindInput;
use roastedduck_types::{LogicalType, Value};

pub(super) fn map_type() -> LogicalType {
    LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR)
}

/// Reads the named parameters of a call. One that is NULL counts as left out.
#[derive(Clone, Copy, Debug)]
pub(super) struct Named<'a>(pub &'a TableFunctionBindInput<'a>);

impl<'a> Named<'a> {
    /// The value as it was given, also if it is NULL.
    pub fn given(self, name: &str) -> Option<&'a Value> {
        self.0
            .named_parameters
            .iter()
            .find(|(given, _)| given.as_bytes().eq_ignore_ascii_case(name.as_bytes()))
            .map(|(_, value)| value)
    }

    fn get(self, name: &str) -> Option<&'a Value> {
        self.given(name).filter(|value| !value.is_null())
    }

    /// Empty if it was not given.
    pub fn text(self, name: &str) -> Result<String> {
        self.get(name)
            .map_or_else(|| Ok(String::new()), Value::to_varchar)
    }

    pub fn flag(self, name: &str) -> Option<bool> {
        self.get(name)?.as_bool()
    }

    pub fn integer(self, name: &str) -> Option<i64> {
        self.get(name)?.as_i64()
    }

    /// The entries of a map. A NULL value is an empty text.
    pub fn entries(self, name: &str) -> Result<Vec<(String, String)>> {
        self.get(name).map_or_else(|| Ok(Vec::new()), entries)
    }

    /// The elements of a list that are not NULL.
    pub fn texts(self, name: &str) -> Result<Vec<String>> {
        self.get(name).map_or_else(|| Ok(Vec::new()), texts)
    }
}

/// The entries of a `MAP(VARCHAR, VARCHAR)`. A NULL value is an empty text.
pub(super) fn entries(map: &Value) -> Result<Vec<(String, String)>> {
    let entries = nullable_entries(map)?;
    Ok(entries
        .into_iter()
        .map(|(key, value)| (key, value.unwrap_or_default()))
        .collect())
}

pub(super) fn nullable_entries(map: &Value) -> Result<Vec<(String, Option<String>)>> {
    let entries = map.children().unwrap_or_default().iter();
    entries
        .filter_map(|entry| match entry.children() {
            Some([key, value]) if !key.is_null() => Some((key, value)),
            _ => None,
        })
        .map(|(key, value)| {
            let value = (!value.is_null()).then(|| value.to_varchar()).transpose()?;
            Ok((key.to_varchar()?, value))
        })
        .collect()
}

pub(super) fn texts(list: &Value) -> Result<Vec<String>> {
    let elements = list.children().unwrap_or_default().iter();
    elements
        .filter(|element| !element.is_null())
        .map(Value::to_varchar)
        .collect()
}

/// The argument `region` of a function.
pub(super) fn one_region(region: &Value, function: &str) -> Result<String> {
    if region.is_null() {
        return Err(Error::invalid_input(format!(
            "{function}: region must not be NULL"
        )));
    }
    let region = region.to_varchar()?;
    if region.is_empty() {
        return Err(Error::invalid_input(format!(
            "{function}: region must not be empty"
        )));
    }
    Ok(region)
}

/// The elements of the argument `regions` that are a text.
pub(super) fn regions(list: &Value, function: &str) -> Result<Vec<String>> {
    if list.is_null() {
        return Err(Error::invalid_input(format!(
            "{function}: region list must not be NULL"
        )));
    }
    let mut regions = texts(list)?;
    regions.retain(|region| !region.is_empty());
    if regions.is_empty() {
        return Err(Error::invalid_input(format!(
            "{function}: region list must not be empty"
        )));
    }
    Ok(regions)
}

/// Sets the value of a key. A new key goes to the end.
pub(super) fn set(entries: &mut Vec<(String, String)>, key: &str, value: impl Into<String>) {
    match entries.iter_mut().find(|(known, _)| known == key) {
        Some((_, known)) => *known = value.into(),
        None => entries.push((key.to_owned(), value.into())),
    }
}

pub(super) fn map(entries: impl IntoIterator<Item = (impl AsRef<str>, impl AsRef<str>)>) -> Value {
    let entries = entries
        .into_iter()
        .map(|(key, value)| (Value::varchar(key.as_ref()), Value::varchar(value.as_ref())))
        .collect();
    Value::map(LogicalType::VARCHAR, LogicalType::VARCHAR, entries)
}

/// Refuses a key that is there twice.
pub(super) fn unique_map(entries: Vec<(Value, Value)>) -> Result<Value> {
    let mut keys = HashSet::with_capacity(entries.len());
    if !entries.iter().all(|(key, _)| keys.insert(key.as_bytes())) {
        return Err(Error::invalid_input("Map keys must be unique."));
    }
    drop(keys);
    Ok(Value::map(LogicalType::VARCHAR, LogicalType::VARCHAR, entries))
}

pub(super) fn null_text() -> Value {
    Value::null(LogicalType::VARCHAR)
}

/// NULL for an empty text.
pub(super) fn optional(text: &str) -> Value {
    if text.is_empty() {
        null_text()
    } else {
        Value::varchar(text)
    }
}
