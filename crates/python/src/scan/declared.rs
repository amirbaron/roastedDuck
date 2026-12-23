//! Columns of Python objects whose type the caller gave.
//!
//! A cell converts as the appender converts a value of a row: with the type the value has in Python,
//! and then with the engine's cast, which reads the settings of the connection.

use super::column::{ObjectRows, verify_map_keys};
use super::implied::{ImpliedKinds, holds_bit_storage};
use super::items::Items;
use crate::error::{Failure, Result};
use crate::from_python::numpy_scalar::{self, Plain};
use crate::from_python::{
    Converter, Kind, as_shape, entries, has_map_format, mixes_list_and_value, temporal, timestamp_nanoseconds,
};
use crate::python::{DATETIME, DUCKDB_VALUE, TIME, string};
use pyo3::prelude::*;
use pyo3::types::{PyByteArray, PyBytes, PyDict, PyString};
use roastedduck_common::Error;
use roastedduck_function::cast::{BoundCastInfo, CastFunctionSet, CastParameters, ValueCast};
use roastedduck_types::vector_ops::copy_rows;
use roastedduck_types::{
    ListEntry, LogicalType, LogicalTypeId as Id, StringT, Time, Timestamp, Value, Vector,
};

/// The type of a column of objects, and where it came from.
#[derive(Clone, Debug)]
pub struct Declared {
    pub kind: LogicalType,
    /// The caller implied the type rather than stating it, so a cell is read only when it is of the
    /// type's kind: a cast could change what it was.
    pub implied: bool,
    /// A cell that holds bytes where the type holds a BIT is refused: a data frame has a BIT as its
    /// storage bytes.
    pub bits_refused: bool,
}

/// Why a declared column could not be read.
#[derive(Debug)]
pub enum Refusable {
    Failed(Failure),
    /// A cell of this type is not of the kind of the column.
    Refused(LogicalType),
}

impl<E: Into<Failure>> From<E> for Refusable {
    fn from(error: E) -> Self {
        Self::Failed(error.into())
    }
}

pub fn scan_declared(
    py: Python<'_>,
    items: &Items,
    rows: ObjectRows<'_>,
    declared: &Declared,
    casts: &CastFunctionSet,
) -> Result<Vector, Refusable> {
    let target = &declared.kind;
    let mut vector = Vector::flat(target.clone(), rows.count);
    let mut cells = Cells::new(declared, casts, rows.count);
    if *target == LogicalType::VARCHAR {
        rows.each(py, items, &mut vector, |cell, vector, row| {
            let Ok(text) = cell.cast_exact::<PyString>() else {
                return cells.read(cell, vector, row);
            };
            let added = match text.to_str() {
                Ok(text) => vector.add_string(text.as_bytes()),
                Err(_) => vector.add_string(string(text)?.as_bytes()),
            };
            vector.values_mut::<StringT>()[row] = added;
            cells.mark_written(row);
            Ok(())
        })?;
    } else if *target == LogicalType::BLOB {
        rows.each(py, items, &mut vector, |cell, vector, row| {
            let added = if let Ok(bytes) = cell.cast_exact::<PyBytes>() {
                vector.add_string(bytes.as_bytes())
            } else if let Ok(bytes) = cell.cast_exact::<PyByteArray>() {
                vector.add_string(&bytes.to_vec())
            } else {
                return cells.read(cell, vector, row);
            };
            vector.values_mut::<StringT>()[row] = added;
            cells.mark_written(row);
            Ok(())
        })?;
    } else if *target == LogicalType::TIME {
        let class = TIME.get(py)?;
        rows.each(py, items, &mut vector, |cell, vector, row| {
            // One with a zone is a TIMETZ, which an implied TIME refuses.
            if !cell.get_type().is(&class) || !cell.getattr("tzinfo")?.is_none() {
                return cells.read(cell, vector, row);
            }
            vector.values_mut::<Time>()[row] = temporal::time_of_day(cell)?;
            cells.mark_written(row);
            Ok(())
        })?;
    } else if *target == LogicalType::TIMESTAMP {
        let class = DATETIME.get(py)?;
        rows.each(py, items, &mut vector, |cell, vector, row| {
            if !cell.get_type().is(&class) {
                return cells.read(cell, vector, row);
            }
            // One with a zone is a TIMESTAMPTZ, which an implied TIMESTAMP refuses.
            let value = temporal::datetime(cell, &LogicalType::UNKNOWN)?;
            match value.as_timestamp() {
                Some(timestamp) if *value.logical_type() == LogicalType::TIMESTAMP => {
                    vector.values_mut::<Timestamp>()[row] = timestamp;
                    cells.mark_written(row);
                    Ok(())
                }
                _ => cells.accept(cell, row, value),
            }
        })?;
    } else if let Some((key, value)) = target
        .map_key_value()
        .filter(|(key, value)| !declared.implied && !cells.bits_refused && is_plain(key) && is_plain(value))
    {
        let mut entries = MapEntries::default();
        rows.each(py, items, &mut vector, |cell, vector, row| {
            // A subclass may iterate in another order than its storage.
            match cell.cast_exact::<PyDict>() {
                Ok(dict) if !(has_map_format(dict)? || mixes_list_and_value(dict)?) => {
                    let entry = entries.push(dict, key, value, &cells.converter())?;
                    vector.values_mut::<ListEntry>()[row] = entry;
                    cells.mark_written(row);
                    Ok(())
                }
                _ => cells.read(cell, vector, row),
            }
        })?;
        entries.write(&mut vector, key, value, casts)?;
    } else {
        rows.each(py, items, &mut vector, |cell, vector, row| {
            cells.read(cell, vector, row)
        })?;
    }
    cells.staged.write(&mut vector, casts)?;
    verify_map_keys(&vector, rows.count)?;
    Ok(vector)
}

type CastValue<'a> = Box<dyn Fn(&Value, &LogicalType) -> Result<Value, Error> + 'a>;

/// The converted cells of one vector.
struct Cells<'a> {
    declared: &'a Declared,
    cast: CastValue<'a>,
    /// What a cell converts to before the cast.
    shape: LogicalType,
    bits_refused: bool,
    kinds: ImpliedKinds<'a>,
    staged: Staged,
}

impl<'a> Cells<'a> {
    fn new(declared: &'a Declared, casts: &'a CastFunctionSet, count: usize) -> Self {
        let target = &declared.kind;
        // A MAP takes a shape for its keys, a STRUCT for its fields, so that a dict is not taken for
        // the keys and values of a MAP, and a timestamp for the unit a nested one is read in.
        let is_shaped = |kind: &LogicalType| match kind.id() {
            Id::Map
            | Id::Struct
            | Id::TimestampNs
            | Id::TimestampTzNs
            | Id::Timestamp
            | Id::TimestampMs
            | Id::TimestampSec => true,
            Id::TimestampTz => declared.implied,
            _ => false,
        };
        let shape = if is_nested(target) && target.contains_type(is_shaped) {
            shape_of(target, !declared.implied)
        } else {
            LogicalType::UNKNOWN
        };
        Self {
            declared,
            cast: Box::new(move |value, kind| value.cast_with(casts, kind, &mut CastParameters::new())),
            shape,
            bits_refused: declared.bits_refused && target.contains_type(|kind| kind.id() == Id::Bit),
            kinds: ImpliedKinds::new(casts),
            staged: Staged::new(count),
        }
    }

    fn converter(&self) -> Converter<'_> {
        Converter {
            cast: Some(&*self.cast),
            nan_as_null: true,
        }
    }

    fn mark_written(&mut self, row: usize) {
        self.staged.written[row] = true;
    }

    fn read(&mut self, cell: &Bound<'_, PyAny>, vector: &mut Vector, row: usize) -> Result<(), Refusable> {
        if cell.is_none() {
            vector.set_null(row);
            self.mark_written(row);
            return Ok(());
        }
        let value = self.value_of(cell)?;
        self.accept(cell, row, value)
    }

    fn accept(&mut self, cell: &Bound<'_, PyAny>, row: usize, value: Value) -> Result<(), Refusable> {
        let target = &self.declared.kind;
        // A duckdb.Value states its type, as a schema does, so a cast of it is meant.
        let refused = (self.declared.implied
            && !self.kinds.fits(&value, target)?
            && !DUCKDB_VALUE.has_loaded_instance(cell)?)
            || (self.bits_refused && holds_bit_storage(&value, target));
        if refused {
            return Err(Refusable::Refused(value.logical_type().clone()));
        }
        self.staged.set(row, value);
        Ok(())
    }

    /// The value a cell has in Python: NaN is NULL at every depth, and a NumPy scalar is the Python
    /// value it stands for.
    fn value_of(&self, cell: &Bound<'_, PyAny>) -> Result<Value> {
        let implied = self.declared.implied;
        // A timestamp of nanoseconds keeps those of a pandas Timestamp. An implied one of a coarser
        // unit sees them too, so that its check refuses what the unit would drop, where a stated one
        // reads the Timestamp as the datetime it also is.
        let (naive, zoned) = match self.declared.kind.id() {
            Id::TimestampNs => (true, false),
            Id::Timestamp | Id::TimestampMs | Id::TimestampSec => (implied, false),
            Id::TimestampTzNs => (false, true),
            Id::TimestampTz => (false, implied),
            _ => (false, false),
        };
        if naive && let Some(nanos) = timestamp_nanoseconds(cell, false)? {
            return Ok(Value::timestamp_ns(nanos));
        }
        if zoned && let Some(nanos) = timestamp_nanoseconds(cell, true)? {
            return Ok(Value::timestamp_tz_ns(nanos));
        }
        let value = match numpy_scalar::plain(cell)? {
            Plain::Object(value) => value,
            Plain::Nanoseconds(nanos) => return Ok(Value::timestamp_ns(nanos)),
        };
        // What has no type of the engine is its text for a stated VARCHAR, and nothing for an implied
        // one.
        if !implied && self.declared.kind.id() == Id::Varchar && Kind::of(&value)? == Kind::Other {
            return Ok(Value::varchar(string(&value.str()?)?));
        }
        self.converter().value(&value, &self.shape)
    }
}

fn is_nested(kind: &LogicalType) -> bool {
    matches!(
        kind.id(),
        Id::Struct | Id::Tuple | Id::List | Id::Map | Id::Array | Id::Union
    )
}

/// Whether the entries of a stated MAP are each cast into the type.
fn is_plain(kind: &LogicalType) -> bool {
    !is_nested(kind) && kind.id() != Id::Variant
}

/// The type a cell of a nested type converts to: its containers and its naive timestamps and no
/// other type, so that a dict becomes a MAP of the keys and values it has in Python, each of which
/// then meets the engine's cast. With `typed_entries` a MAP keeps the types of its keys and values
/// that have no children, so that each entry is cast by itself rather than into their common type;
/// an implied type keeps the types the entries have, for the check of their kind.
fn shape_of(kind: &LogicalType, typed_entries: bool) -> LogicalType {
    let entry = |kind: &LogicalType| {
        if typed_entries && is_plain(kind) {
            kind.clone()
        } else {
            shape_of(kind, typed_entries)
        }
    };
    let child =
        |kind: Option<&LogicalType>| kind.map_or(LogicalType::UNKNOWN, |kind| shape_of(kind, typed_entries));
    as_shape(match kind.id() {
        Id::Struct => {
            let fields = kind.struct_children().unwrap_or_default().iter();
            LogicalType::struct_type(
                fields
                    .map(|(name, field)| (name.clone(), shape_of(field, typed_entries)))
                    .collect(),
            )
        }
        Id::List => LogicalType::list(child(kind.child_type())),
        Id::Array => {
            let size = kind.array_child().map_or(0, |(_, size)| size);
            LogicalType::array(child(kind.child_type()), size)
        }
        Id::Map => match kind.map_key_value() {
            Some((key, value)) => LogicalType::map(entry(key), entry(value)),
            None => return LogicalType::UNKNOWN,
        },
        Id::TimestampNs | Id::TimestampTzNs => kind.clone(),
        // An implied unit sees the nanoseconds it would drop, as at the top.
        Id::Timestamp | Id::TimestampMs | Id::TimestampSec if typed_entries => kind.clone(),
        Id::Timestamp | Id::TimestampMs | Id::TimestampSec => LogicalType::TIMESTAMP_NS,
        Id::TimestampTz if !typed_entries => LogicalType::TIMESTAMP_TZ_NS,
        _ => return LogicalType::UNKNOWN,
    })
}

/// The values of one vector on their way into it. When they share one type the engine casts them
/// together, which costs a fraction of a cast for each.
struct Staged {
    values: Vec<Option<Value>>,
    /// The rows that are in the vector already.
    written: Vec<bool>,
    /// The type of the values, until two differ.
    source: Option<LogicalType>,
    is_uniform: bool,
}

impl Staged {
    fn new(count: usize) -> Self {
        Self {
            values: vec![None; count],
            written: vec![false; count],
            source: None,
            is_uniform: true,
        }
    }

    fn set(&mut self, row: usize, value: Value) {
        if value.is_null() {
            return;
        }
        match &self.source {
            None => self.source = Some(value.logical_type().clone()),
            Some(source) if source != value.logical_type() => self.is_uniform = false,
            Some(_) => {}
        }
        self.values[row] = Some(value);
    }

    fn write(self, vector: &mut Vector, casts: &CastFunctionSet) -> Result<(), Error> {
        let target = vector.logical_type().clone();
        let missing = self.values.iter().zip(&self.written).enumerate();
        for (row, _) in missing.filter(|(_, (value, written))| value.is_none() && !**written) {
            vector.set_null(row);
        }
        let present = self
            .values
            .iter()
            .enumerate()
            .filter_map(|(row, value)| Some((row, value.as_ref()?)));
        let Some(source) = self.source.filter(|source| self.is_uniform && *source != target) else {
            let mut known = KnownCasts {
                casts,
                target: &target,
                bound: Vec::new(),
            };
            for (row, value) in present {
                if *value.logical_type() == target {
                    vector.set_value(row, value)?;
                } else {
                    vector.set_value(row, &known.cast(value)?)?;
                }
            }
            return Ok(());
        };
        // Only the values present enter the cast, so that a NULL row never meets one that would give
        // it a shape of its own, as a UNION member that is NULL.
        let rows: Vec<usize> = present.clone().map(|(row, _)| row).collect();
        let mut values = Vector::flat(source.clone(), rows.len());
        for (index, (_, value)) in present.enumerate() {
            values.set_value(index, value)?;
        }
        let mut cast = Vector::flat(target.clone(), rows.len());
        casts.get_cast_function(&source, &target)?.execute(
            &values,
            &mut cast,
            rows.len(),
            &mut CastParameters::new(),
        )?;
        let mut copied = 0;
        for run in rows.chunk_by(|row, next| row + 1 == *next) {
            copy_rows(&cast, copied, run.len(), vector, run[0])?;
            copied += run.len();
        }
        Ok(())
    }
}

/// The casts into one type, looked up once for each source type: finding one costs more than
/// casting a value. Dicts give a STRUCT type for each set of keys, so only the first ones are kept.
struct KnownCasts<'a> {
    casts: &'a CastFunctionSet,
    target: &'a LogicalType,
    bound: Vec<(LogicalType, BoundCastInfo)>,
}

impl KnownCasts<'_> {
    const KEPT: usize = 16;

    fn cast(&mut self, value: &Value) -> Result<Value, Error> {
        let source = value.logical_type();
        let bound = if let Some((_, bound)) = self.bound.iter().find(|(known, _)| known == source) {
            bound.clone()
        } else {
            let bound = self.casts.get_cast_function(source, self.target)?;
            if self.bound.len() < Self::KEPT {
                self.bound.push((source.clone(), bound.clone()));
            }
            bound
        };
        let mut result = Vector::flat(self.target.clone(), 1);
        bound.execute(
            &Vector::constant(value)?,
            &mut result,
            1,
            &mut CastParameters::new(),
        )?;
        Ok(result.get_value(0))
    }
}

/// The entries of the dicts of a MAP column, which are cast together: a MAP value for each cell
/// would build a STRUCT value for each entry.
#[derive(Default)]
struct MapEntries {
    keys: Vec<Value>,
    values: Vec<Value>,
}

impl MapEntries {
    fn push(
        &mut self,
        dict: &Bound<'_, PyDict>,
        key_type: &LogicalType,
        value_type: &LogicalType,
        converter: &Converter<'_>,
    ) -> Result<ListEntry> {
        let start = self.keys.len();
        let (keys, values) = entries(dict)?;
        for key in keys {
            self.keys.push(converter.timestamp(&key, key_type)?);
        }
        for value in values {
            self.values.push(converter.timestamp(&value, value_type)?);
        }
        let length = self.keys.len().min(self.values.len()) - start;
        self.keys.truncate(start + length);
        self.values.truncate(start + length);
        Ok(ListEntry::new(start, length))
    }

    fn write(
        self,
        vector: &mut Vector,
        key_type: &LogicalType,
        value_type: &LogicalType,
        casts: &CastFunctionSet,
    ) -> Result<(), Error> {
        let count = self.keys.len();
        let entry_type = vector.logical_type().child_type().cloned();
        let entry_type =
            entry_type.ok_or_else(|| Error::internal("a MAP without the type of its entries"))?;
        let column = |values: Vec<Value>, kind: &LogicalType| -> Result<Vector, Error> {
            let mut column = Vector::flat(kind.clone(), count);
            let mut staged = Staged::new(count);
            for (row, value) in values.into_iter().enumerate() {
                staged.set(row, value);
            }
            staged.write(&mut column, casts)?;
            Ok(column)
        };
        let children = vec![column(self.keys, key_type)?, column(self.values, value_type)?];
        vector.set_list_child(Vector::flat_with_children(entry_type, children, count), count);
        Ok(())
    }
}
