//! A column of a result as a NumPy array.

use super::array::NewArray;
use super::dtype;
use crate::error::{Failure, Result};
use crate::python::NUMPY;
use crate::to_python::Reader;
use pyo3::prelude::*;
use pyo3::types::{PyByteArray, PyBytes};
use roastedduck_common::{Error, byte_format};
use roastedduck_function::cast::numeric::i128_to_f64;
use roastedduck_types::{
    Date, Interval, ListEntry, LogicalType, LogicalTypeId as Id, NativeType, PhysicalType, Sel, StringT,
    Vector,
};
use std::cell::RefCell;

/// What the columns of one result share.
pub struct Arrays<'a, 'py> {
    py: Python<'py>,
    reader: Reader<'a, 'py>,
    /// Whether the arrays become a data frame, which has its own missing values for text.
    for_pandas: bool,
    empty: Bound<'py, PyAny>,
    dtype: Bound<'py, PyAny>,
    dtypes: RefCell<Vec<(&'static str, Bound<'py, PyAny>)>>,
}

impl<'a, 'py> Arrays<'a, 'py> {
    pub fn new(py: Python<'py>, time_zone: &'a str, for_pandas: bool) -> Result<Self> {
        let numpy = NUMPY.get(py)?;
        Ok(Self {
            py,
            reader: Reader::new(py, time_zone),
            for_pandas,
            empty: numpy.getattr("empty")?,
            dtype: numpy.getattr("dtype")?,
            dtypes: RefCell::default(),
        })
    }

    /// An array to be filled. A LIST column makes one per row, so the dtypes are kept.
    fn allocate(&self, name: &'static str, length: usize) -> Result<NewArray<'py>> {
        let known = self
            .dtypes
            .borrow()
            .iter()
            .find(|(known, _)| *known == name)
            .map(|(_, dtype)| dtype.clone());
        let dtype = if let Some(dtype) = known {
            dtype
        } else {
            let dtype = self.dtype.call1((name,))?;
            self.dtypes.borrow_mut().push((name, dtype.clone()));
            dtype
        };
        NewArray::new(&self.empty, length, &dtype)
    }
}

/// One column on its way into an array, with room for more rows than it has.
pub struct ColumnArray<'py> {
    data: NewArray<'py>,
    /// Whether each row is masked; empty until a row is.
    mask: Vec<bool>,
    count: usize,
}

impl<'py> ColumnArray<'py> {
    pub fn new(arrays: &Arrays<'_, 'py>, kind: &LogicalType, capacity: usize) -> Result<Self> {
        Ok(Self {
            data: arrays.allocate(dtype::name_for(kind)?, capacity)?,
            mask: Vec::new(),
            count: 0,
        })
    }

    /// The masks up to row `end`.
    fn mask_to(&mut self, end: usize) -> &mut [bool] {
        if self.mask.len() < end {
            self.mask.resize(self.data.length().max(end), false);
        }
        &mut self.mask[..end]
    }

    fn mask_row(&mut self, index: usize) {
        self.mask_to(index + 1)[index] = true;
    }

    /// Appends the rows `start..start + count` of a vector.
    pub fn append(
        &mut self,
        arrays: &Arrays<'_, 'py>,
        vector: &Vector,
        start: usize,
        count: usize,
    ) -> Result<()> {
        let needed = self.count + count;
        if needed > self.data.length() {
            self.data.resize(needed.max(2 * self.data.length()))?;
        }
        let rows = (start, count);
        match vector.logical_type().id() {
            Id::Boolean => self.plain::<bool>(vector, rows),
            Id::TinyInt => self.plain::<i8>(vector, rows),
            Id::SmallInt => self.plain::<i16>(vector, rows),
            Id::Integer => self.plain::<i32>(vector, rows),
            Id::BigInt
            | Id::Timestamp
            | Id::TimestampTz
            | Id::TimestampTzNs
            | Id::TimestampSec
            | Id::TimestampMs
            | Id::TimestampNs => self.plain::<i64>(vector, rows),
            Id::UTinyInt => self.plain::<u8>(vector, rows),
            Id::USmallInt => self.plain::<u16>(vector, rows),
            Id::UInteger => self.plain::<u32>(vector, rows),
            Id::UBigInt => self.plain::<u64>(vector, rows),
            Id::Float => self.plain::<f32>(vector, rows),
            Id::Double => self.plain::<f64>(vector, rows),
            Id::HugeInt => self.numbers(vector, rows, |value: i128| Ok(i128_to_f64(value)))?,
            Id::Decimal => self.decimals(vector, rows)?,
            Id::Enum => self.codes(vector, rows)?,
            Id::Date => self.numbers(vector, rows, |date: Date| {
                date.epoch_micros().ok_or_else(|| {
                    Error::conversion(format!("Could not convert DATE ({date}) to microseconds")).into()
                })
            })?,
            Id::Interval => self.numbers(vector, rows, micros_of)?,
            _ => self.objects(arrays, vector, rows)?,
        }
        self.count = needed;
        Ok(())
    }

    /// Items that are the same in the engine and in NumPy.
    fn plain<T: NativeType + Default>(&mut self, vector: &Vector, (start, count): (usize, usize)) {
        if !matches!(vector.sel(), Sel::Identity) {
            // The conversion does nothing, so it cannot fail.
            let _ = self.numbers(vector, (start, count), |value: T| Ok(value));
            return;
        }
        let validity = vector.validity();
        let first = self.count;
        // SAFETY: the dtype of the array is that of the type.
        let items = unsafe { self.data.items::<T>(first, count) };
        let values = &vector.values::<T>()[start..start + count];
        if validity.is_all_valid() {
            items.write_copy_of_slice(values);
            return;
        }
        let mut any_null = false;
        for (word, (items, values)) in items.chunks_mut(64).zip(values.chunks(64)).enumerate() {
            let valid = validity.word_from(start + word * 64);
            any_null |= !valid << (64 - items.len()) != 0;
            for (bit, (item, value)) in items.iter_mut().zip(values).enumerate() {
                item.write(if valid >> bit & 1 == 1 {
                    *value
                } else {
                    T::default()
                });
            }
        }
        if any_null {
            let masks = &mut self.mask_to(first + count)[first..];
            for (word, masks) in masks.chunks_mut(64).enumerate() {
                let valid = validity.word_from(start + word * 64);
                for (bit, mask) in masks.iter_mut().enumerate() {
                    *mask = valid >> bit & 1 == 0;
                }
            }
        }
    }

    /// Items computed from the engine's values. A NULL row holds zero and is masked.
    fn numbers<S: NativeType, T: Default>(
        &mut self,
        vector: &Vector,
        (start, count): (usize, usize),
        mut convert: impl FnMut(S) -> Result<T>,
    ) -> Result<()> {
        let view = vector.unified::<S>();
        let has_nulls = !view.validity.is_all_valid();
        // SAFETY: the dtype of the array is that of the type.
        let items = unsafe { self.data.items::<T>(self.count, count) };
        for (row, item) in items.iter_mut().enumerate() {
            item.write(match view.get(start + row) {
                Some(value) => convert(value)?,
                None => T::default(),
            });
        }
        if has_nulls {
            for row in 0..count {
                if !view.is_valid(start + row) {
                    self.mask_row(self.count + row);
                }
            }
        }
        Ok(())
    }

    fn decimals(&mut self, vector: &Vector, rows: (usize, usize)) -> Result<()> {
        let scale = vector
            .logical_type()
            .decimal_properties()
            .map_or(0, |(_, scale)| scale);
        let division = 10_f64.powi(scale.into());
        match vector.logical_type().physical_type() {
            PhysicalType::Int16 => self.numbers(vector, rows, |value: i16| Ok(f64::from(value) / division)),
            PhysicalType::Int32 => self.numbers(vector, rows, |value: i32| Ok(f64::from(value) / division)),
            PhysicalType::Int64 => self.numbers(vector, rows, |value: i64| Ok(value as f64 / division)),
            _ => self.numbers(vector, rows, |value: i128| Ok(i128_to_f64(value) / division)),
        }
    }

    /// The codes of an ENUM column, where -1 stands for NULL.
    fn codes(&mut self, vector: &Vector, rows: (usize, usize)) -> Result<()> {
        match vector.logical_type().physical_type() {
            PhysicalType::UInt8 => self.codes_from::<u8>(vector, rows),
            PhysicalType::UInt16 => self.codes_from::<u16>(vector, rows),
            _ => self.codes_from::<u32>(vector, rows),
        }
    }

    fn codes_from<S: NativeType + Into<u32>>(&mut self, vector: &Vector, rows: (usize, usize)) -> Result<()> {
        match dtype::name_for(vector.logical_type())? {
            "int8" => self.codes_into::<S, i8>(vector, rows, |code| code as i8),
            "int16" => self.codes_into::<S, i16>(vector, rows, |code| code as i16),
            _ => self.codes_into::<S, i32>(vector, rows, |code| code as i32),
        }
        Ok(())
    }

    fn codes_into<S: NativeType + Into<u32>, T>(
        &mut self,
        vector: &Vector,
        (start, count): (usize, usize),
        code: impl Fn(u32) -> T,
    ) {
        let view = vector.unified::<S>();
        // SAFETY: the dtype of the array is that of the type.
        let items = unsafe { self.data.items::<T>(self.count, count) };
        for (row, item) in items.iter_mut().enumerate() {
            item.write(code(view.get(start + row).map_or(u32::MAX, Into::into)));
        }
    }

    fn objects(
        &mut self,
        arrays: &Arrays<'_, 'py>,
        vector: &Vector,
        (start, count): (usize, usize),
    ) -> Result<()> {
        let py = arrays.py;
        // A data frame shows a missing text as None.
        let masks_null =
            !arrays.for_pandas || !matches!(vector.logical_type().id(), Id::Varchar | Id::SqlNull);
        let store = |this: &mut Self, row: usize, value: Option<Bound<'py, PyAny>>| {
            let index = this.count + row;
            if value.is_none() && masks_null {
                this.mask_row(index);
            }
            let value = value.unwrap_or_else(|| py.None().into_bound(py));
            // SAFETY: these types have the dtype `object`.
            unsafe { this.data.store(index, value) };
        };
        let bytes = |store: &mut dyn FnMut(usize, Option<Bound<'py, PyAny>>),
                     make: &dyn Fn(&[u8]) -> Bound<'py, PyAny>| {
            let view = vector.unified::<StringT>();
            for row in 0..count {
                let value = view.get(start + row);
                store(row, value.map(|value| make(vector.string_value(&value))));
            }
        };
        match vector.logical_type().id() {
            Id::Blob | Id::Geometry => bytes(&mut |row, value| store(self, row, value), &|value| {
                PyByteArray::new(py, value).into_any()
            }),
            Id::Bit => bytes(&mut |row, value| store(self, row, value), &|value| {
                PyBytes::new(py, value).into_any()
            }),
            Id::List => {
                let (child, _) = vector.list_child().ok_or_else(malformed)?;
                let view = vector.unified::<ListEntry>();
                for row in 0..count {
                    let value = view
                        .get(start + row)
                        .map(|entry| elements(arrays, child, entry.range().start, entry.range().len()))
                        .transpose()?;
                    store(self, row, value);
                }
            }
            Id::Array => {
                let child = vector.array_child().ok_or_else(malformed)?;
                let size = vector
                    .logical_type()
                    .array_child()
                    .map_or(0, |(_, size)| size as usize);
                let slots = vector.sel();
                for row in start..start + count {
                    let value = (!vector.is_null(row))
                        .then(|| elements(arrays, child, slots.slot(row) * size, size))
                        .transpose()?;
                    store(self, row - start, value);
                }
            }
            Id::SqlNull => {
                for row in 0..count {
                    store(self, row, None);
                }
            }
            Id::Varchar
            | Id::Time
            | Id::TimeNs
            | Id::Uuid
            | Id::Map
            | Id::Union
            | Id::Struct
            | Id::Tuple
            | Id::Variant => {
                let values = arrays.reader.rows(vector, start, start + count)?;
                for (row, value) in values.into_iter().enumerate() {
                    let is_null = vector.is_null(start + row);
                    store(self, row, (!is_null).then_some(value));
                }
            }
            _ => {
                return Err(Error::not_implemented(byte_format!(
                    "Unsupported type \"{}\"",
                    vector.logical_type().to_bytes()
                ))
                .into());
            }
        }
        Ok(())
    }

    /// The finished array, a masked one when a row is NULL.
    pub fn finish(mut self, arrays: &Arrays<'_, 'py>) -> Result<Bound<'py, PyAny>> {
        self.data.resize(self.count)?;
        let values = self.data.into_object();
        if self.mask.is_empty() {
            return Ok(values);
        }
        self.mask.resize(self.count, false);
        let mut mask = arrays.allocate("bool", self.count)?;
        // SAFETY: NumPy's bool is one byte of 0 or 1.
        unsafe { mask.items::<bool>(0, self.count) }.write_copy_of_slice(&self.mask);
        Ok(arrays
            .py
            .import("numpy.ma")?
            .call_method1("masked_array", (values, mask.into_object()))?)
    }
}

fn micros_of(interval: Interval) -> Result<i64> {
    let part = |count: i32, micros: i64, name: &str| {
        i64::from(count)
            .checked_mul(micros)
            .ok_or_else(|| Error::conversion(format!("Could not convert {name} to Microseconds")))
    };
    let months = part(
        interval.months,
        Interval::DAYS_PER_MONTH * Interval::MICROS_PER_DAY,
        "Month",
    )?;
    let days = part(interval.days, Interval::MICROS_PER_DAY, "Day")?;
    interval
        .micros
        .checked_add(months)
        .and_then(|micros| micros.checked_add(days))
        .ok_or_else(|| Error::conversion("Could not convert Interval to Microseconds").into())
}

/// The elements of one LIST or ARRAY, which are an array of their own.
fn elements<'py>(
    arrays: &Arrays<'_, 'py>,
    child: &Vector,
    start: usize,
    count: usize,
) -> Result<Bound<'py, PyAny>> {
    let mut column = ColumnArray::new(arrays, child.logical_type(), count)?;
    column.append(arrays, child, start, count)?;
    column.finish(arrays)
}

fn malformed() -> Failure {
    Error::internal("A nested vector lacks the children of its type").into()
}
