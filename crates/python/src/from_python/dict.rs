//! A dict as a STRUCT or a MAP.

use super::{Converter, is_list_like, is_shape, list_of, max_type};
use crate::error::{Failure, Result, invalid_input};
use crate::python::string;
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyTuple};
use roastedduck_common::{ByteString, Error, byte_format};
use roastedduck_function::cast::ValueCast;
use roastedduck_types::{LogicalType, LogicalTypeId as Id, Value};
use std::collections::{HashMap, HashSet};

/// The entries of a dict that has exactly a `key` and a `value`.
fn key_and_value<'py>(dict: &Bound<'py, PyDict>) -> Result<Option<(Bound<'py, PyAny>, Bound<'py, PyAny>)>> {
    if dict.len() != 2 {
        return Ok(None);
    }
    let py = dict.py();
    let (keys, values) = (
        dict.get_item(intern!(py, "key"))?,
        dict.get_item(intern!(py, "value"))?,
    );
    Ok(keys.zip(values))
}

/// Whether the dict is `{'key': [...], 'value': [...]}`: two lists of one length are the keys and
/// values of a MAP, and None on both sides or beside a list is a NULL MAP. Any other dict is a
/// plain one.
pub fn has_map_format(dict: &Bound<'_, PyDict>) -> Result<bool> {
    let Some((keys, values)) = key_and_value(dict)? else {
        return Ok(false);
    };
    if keys.is_none() || values.is_none() {
        return Ok((keys.is_none() || is_list_like(&keys)?) && (values.is_none() || is_list_like(&values)?));
    }
    Ok(is_list_like(&keys)? && is_list_like(&values)? && keys.len()? == values.len()?)
}

/// Whether the dict has a list as `key` and a plain value as `value`, or the other way round: a
/// STRUCT of those fields without a target, and refused for a MAP.
pub fn mixes_list_and_value(dict: &Bound<'_, PyDict>) -> Result<bool> {
    match key_and_value(dict)? {
        Some((keys, values)) if !keys.is_none() && !values.is_none() => {
            Ok(is_list_like(&keys)? != is_list_like(&values)?)
        }
        _ => Ok(false),
    }
}

/// The keys and values as the dict's own methods list them: a subclass such as an `OrderedDict` may
/// keep another order than its storage.
pub fn entries<'py>(dict: &Bound<'py, PyDict>) -> PyResult<(Bound<'py, PyList>, Bound<'py, PyList>)> {
    if dict.is_exact_instance_of::<PyDict>() {
        return Ok((dict.keys(), dict.values()));
    }
    let list = |method: &str| {
        let list = PyList::empty(dict.py());
        list.call_method1("extend", (dict.call_method0(method)?,))?;
        Ok::<_, PyErr>(list)
    };
    Ok((list("keys")?, list("values")?))
}

fn empty_map() -> Value {
    Value::map(LogicalType::SQLNULL, LogicalType::SQLNULL, Vec::new())
}

fn null_map() -> Value {
    Value::null(LogicalType::map(LogicalType::SQLNULL, LogicalType::SQLNULL))
}

fn contains_unknown(kind: &LogicalType) -> bool {
    kind.id() == Id::Unknown
        || kind.child_type().is_some_and(contains_unknown)
        || kind
            .map_key_value()
            .is_some_and(|(key, value)| contains_unknown(key) || contains_unknown(value))
        || kind
            .struct_children()
            .or_else(|| kind.union_members())
            .is_some_and(|fields| fields.iter().any(|(_, field)| contains_unknown(field)))
}

fn map_of(
    key_type: &LogicalType,
    value_type: &LogicalType,
    keys: Vec<Value>,
    values: Vec<Value>,
) -> Result<Value> {
    let mut seen = HashSet::with_capacity(keys.len());
    let mut entries = Vec::with_capacity(keys.len());
    for (key, value) in list_of(keys, key_type)?.into_iter().zip(values) {
        if key.is_null() {
            return Err(invalid_input("Map keys can not be NULL."));
        }
        if !seen.insert(key.clone()) {
            return Err(invalid_input("Map keys must be unique."));
        }
        entries.push((key, value.default_cast_as(value_type)?));
    }
    Ok(Value::map(key_type.clone(), value_type.clone(), entries))
}

/// The name a key gives a field. MAP values come back from the engine as dicts whose keys need
/// not be strings.
fn field_name(key: &Bound<'_, PyAny>) -> Result<ByteString> {
    Ok(string(&key.str()?)?.into())
}

impl Converter<'_> {
    pub(super) fn dict(&self, dict: &Bound<'_, PyDict>, target: &LogicalType) -> Result<Value> {
        match target.id() {
            Id::Struct | Id::Tuple => self.dict_to_struct(dict, target),
            Id::Map => self.dict_to_map(dict, target),
            _ if dict.is_empty() => Ok(empty_map()),
            _ if has_map_format(dict)? => self.lists_to_map(dict, &LogicalType::UNKNOWN),
            _ => self.dict_to_struct(dict, &LogicalType::UNKNOWN),
        }
    }

    fn dict_to_struct(&self, dict: &Bound<'_, PyDict>, target: &LogicalType) -> Result<Value> {
        let fields = target.struct_children();
        // A shape gives only the containers of the values below it: the dict's own keys name the
        // fields, and each value takes the shape of the field of its name.
        let Some(fields) = fields.filter(|_| !is_shape(target)) else {
            return self.dict_to_own_struct(dict, fields.unwrap_or_default());
        };
        let mismatch = || -> Failure {
            match dict.str() {
                Ok(shown) => Error::invalid_input(byte_format!(
                    "We could not convert the object {} to the desired target type ({})",
                    shown.to_string_lossy().as_bytes(),
                    target.to_bytes()
                ))
                .into(),
                Err(error) => error.into(),
            }
        };
        let (keys, values) = entries(dict)?;
        if keys.len() != fields.len() {
            return Err(mismatch());
        }
        let mut children = Vec::with_capacity(fields.len());
        if target.is_unnamed_struct() {
            for (index, (name, kind)) in fields.iter().enumerate() {
                children.push((name.clone(), self.value(&values.get_item(index)?, kind)?));
            }
            return Ok(Value::struct_value(children));
        }
        // Keys that are distinct in Python but equal as identifiers would both claim one field.
        let mut positions = HashMap::with_capacity(keys.len());
        for (index, key) in keys.iter().enumerate() {
            if positions
                .insert(field_name(&key)?.to_ascii_lowercase(), index)
                .is_some()
            {
                return Err(mismatch());
            }
        }
        // Every field finds its key before any value converts, so that a missing key never shows
        // as an error of a cast.
        let mut found = Vec::with_capacity(fields.len());
        for (name, _) in fields {
            found.push(
                positions
                    .remove(&name.to_ascii_lowercase())
                    .ok_or_else(mismatch)?,
            );
        }
        for (index, (name, kind)) in found.into_iter().zip(fields) {
            children.push((name.clone(), self.value(&values.get_item(index)?, kind)?));
        }
        Ok(Value::struct_value(children))
    }

    fn dict_to_own_struct(
        &self,
        dict: &Bound<'_, PyDict>,
        shapes: &[(ByteString, LogicalType)],
    ) -> Result<Value> {
        let (keys, values) = entries(dict)?;
        let mut children = Vec::with_capacity(values.len());
        // Fields usually come in the order of the shape, so the names are only indexed for a key
        // that is not in its place.
        let mut index_of: Option<HashMap<ByteString, usize>> = None;
        for (position, key) in keys.iter().enumerate() {
            let name = field_name(&key)?;
            let shape = match shapes.get(position) {
                Some((field, shape)) if field.eq_ignore_ascii_case(&name) => Some(shape),
                _ if shapes.is_empty() => None,
                _ => index_of
                    .get_or_insert_with(|| {
                        let names = shapes.iter().enumerate();
                        names
                            .map(|(index, (name, _))| (name.to_ascii_lowercase(), index))
                            .collect()
                    })
                    .get(&name.to_ascii_lowercase())
                    .map(|index| &shapes[*index].1),
            };
            let value = self.value(
                &values.get_item(position)?,
                shape.unwrap_or(&LogicalType::UNKNOWN),
            )?;
            children.push((name, value));
        }
        Ok(Value::struct_value(children))
    }

    fn dict_to_map(&self, dict: &Bound<'_, PyDict>, target: &LogicalType) -> Result<Value> {
        if has_map_format(dict)? {
            return self.lists_to_map(dict, target);
        }
        if mixes_list_and_value(dict)?
            && let Some((keys, values)) = key_and_value(dict)?
        {
            let keys = self.value(&keys, &LogicalType::UNKNOWN)?;
            let values = self.value(&values, &LogicalType::UNKNOWN)?;
            return Err(lists_mismatch(&keys, &values));
        }
        if dict.is_empty() {
            return Ok(empty_map());
        }
        let (keys, values) = entries(dict)?;
        self.map_from_entries(&keys, &values, target)
    }

    /// The MAP of `{'key': [...], 'value': [...]}`.
    fn lists_to_map(&self, dict: &Bound<'_, PyDict>, target: &LogicalType) -> Result<Value> {
        let (_, lists) = entries(dict)?;
        let (keys, values) = (lists.get_item(0)?, lists.get_item(1)?);
        if keys.is_none() || values.is_none() {
            return Ok(null_map());
        }
        if keys.len()? == 0 {
            return Ok(empty_map());
        }
        if is_shape(target) {
            let items = |list: &Bound<'_, PyAny>| -> Result<Py<PyList>> {
                let items = if list.is_instance_of::<PyList>() || list.is_instance_of::<PyTuple>() {
                    list.clone()
                } else {
                    list.call_method0("tolist")?
                };
                let list = PyList::empty(items.py());
                list.call_method1("extend", (items,))?;
                Ok(list.unbind())
            };
            let py = dict.py();
            return self.map_from_entries(items(&keys)?.bind(py), items(&values)?.bind(py), target);
        }
        let (key_target, value_target) = match target.map_key_value() {
            Some((key, value)) => (LogicalType::list(key.clone()), LogicalType::list(value.clone())),
            None => (LogicalType::UNKNOWN, LogicalType::UNKNOWN),
        };
        let keys = self.value(&keys, &key_target)?;
        let values = self.value(&values, &value_target)?;
        let length = |list: &Value| {
            (list.logical_type().id() == Id::List).then(|| list.children().map_or(0, <[Value]>::len))
        };
        if length(&keys).is_none() || length(&keys) != length(&values) {
            return Err(lists_mismatch(&keys, &values));
        }
        let common = |list: &Value| {
            list.children()
                .unwrap_or_default()
                .iter()
                .fold(LogicalType::SQLNULL, |common, value| {
                    max_type(&common, value.logical_type())
                })
        };
        map_of(
            &common(&keys),
            &common(&values),
            keys.children().unwrap_or_default().to_vec(),
            values.children().unwrap_or_default().to_vec(),
        )
    }

    fn map_from_entries(
        &self,
        keys: &Bound<'_, PyList>,
        values: &Bound<'_, PyList>,
        target: &LogicalType,
    ) -> Result<Value> {
        const UNKNOWN: &LogicalType = &LogicalType::UNKNOWN;
        let shape = is_shape(target);
        let (key_target, value_target) = target.map_key_value().unwrap_or((UNKNOWN, UNKNOWN));
        let convert = |object: &Bound<'_, PyAny>, target: &LogicalType| {
            if shape {
                self.map_entry(object, target)
            } else {
                self.value(object, target)
            }
        };
        let (mut key_type, mut value_type) = (LogicalType::SQLNULL, LogicalType::SQLNULL);
        let (mut new_keys, mut new_values) = (Vec::with_capacity(keys.len()), Vec::with_capacity(keys.len()));
        for index in 0..keys.len() {
            let key = convert(&keys.get_item(index)?, key_target)?;
            let value = convert(&values.get_item(index)?, value_target)?;
            key_type = max_type(&key_type, key.logical_type());
            value_type = max_type(&value_type, value.logical_type());
            new_keys.push(key);
            new_values.push(value);
        }
        // UNKNOWN in a target asks for no type there, and the engine holds no MAP of it.
        let settle = |found: LogicalType, target: &LogicalType| {
            if found.id() == Id::SqlNull && !contains_unknown(target) && !is_shape(target) {
                target.clone()
            } else {
                found
            }
        };
        map_of(
            &settle(key_type, key_target),
            &settle(value_type, value_target),
            new_keys,
            new_values,
        )
    }

    /// A key or value of a shaped MAP. One whose type has no children converts without a target
    /// and is then cast with the connection's settings, as a value of a column is, so that it
    /// does not take the common type of its siblings first: 2**60 + 1 beside 1.0 would round.
    fn map_entry(&self, object: &Bound<'_, PyAny>, target: &LogicalType) -> Result<Value> {
        let nested = matches!(
            target.id(),
            Id::List | Id::Array | Id::Struct | Id::Tuple | Id::Map | Id::Variant | Id::Union | Id::Unknown
        );
        if nested || is_shape(target) {
            return self.value(object, target);
        }
        let value = self.timestamp(object, target)?;
        match self.cast {
            Some(cast) => Ok(cast(&value, target)?),
            None => Ok(value.default_cast_as(target)?),
        }
    }
}

fn lists_mismatch(keys: &Value, values: &Value) -> Failure {
    Error::invalid_input(byte_format!(
        "A dict of 'key' and 'value' for a MAP takes a list of keys and a list of values, not {} and {}",
        keys.logical_type().to_bytes(),
        values.logical_type().to_bytes()
    ))
    .into()
}
