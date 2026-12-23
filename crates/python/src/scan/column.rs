//! One column of a frame, and how its rows get into a vector.

use super::arrow_strings::ArrowStrings;
use super::declared::{Declared, Refusable, scan_declared};
use super::items::{Items, Mask};
use crate::engine::connection::ConnectionState;
use crate::error::Result;
use crate::from_python::Converter;
use crate::gil;
use crate::numpy::dtype::{Dtype, Item};
use crate::python::{NUMPY_MASKED, PANDAS_NA, PANDAS_NAT, string};
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::{PyFloat, PyString};
use roastedduck_common::Error;
use roastedduck_function::cast::CastFunctionSet;
use roastedduck_types::{
    Interval, ListEntry, LogicalType, LogicalTypeId as Id, NativeType, PhysicalType, StringHeap, StringT,
    Timestamp, ValidityMask, Vector,
};

/// The integers a categorical column has as codes.
#[derive(Clone, Copy, Debug)]
pub enum CodeWidth {
    One,
    Two,
    Four,
    Eight,
}

#[derive(Debug)]
pub enum Cells {
    /// Items of a fixed width that NumPy stores as the engine does, or almost.
    Plain(Items, Dtype),
    /// The codes of an ENUM, where -1 is NULL.
    Codes(Items, CodeWidth),
    /// Objects read as text.
    Text(Items),
    /// Objects of the type the column was found to have.
    Objects(Items),
    /// Objects converted to a type the caller gave.
    Declared(Items, Declared),
    /// The strings of a pandas column that Arrow stores.
    Arrow(ArrowStrings),
}

#[derive(Debug)]
pub struct Column {
    pub name: String,
    pub kind: LogicalType,
    pub cells: Cells,
    pub mask: Option<Mask>,
}

/// What reading a column needs of the connection.
pub struct ScanContext<'a> {
    pub state: &'a ConnectionState,
    pub casts: &'a CastFunctionSet,
}

impl Column {
    pub fn is_declared(&self) -> bool {
        matches!(self.cells, Cells::Declared(..))
    }

    /// Reads the rows `start..start + count`, which the column has, on a thread of the engine.
    pub fn scan(&self, context: &ScanContext<'_>, start: usize, count: usize) -> Result<Vector, Error> {
        match &self.cells {
            Cells::Text(_) | Cells::Objects(_) | Cells::Declared(..) => {
                gil::enter(Some(context.state), |py| {
                    match self.read(py, context.casts, start, count) {
                        Ok(vector) => Ok(vector),
                        Err(Refusable::Failed(failure)) => Err(failure),
                        Err(Refusable::Refused(_)) => Err(Error::internal(
                            "a value is not of the kind of its column's implied type",
                        )
                        .into()),
                    }
                })
            }
            _ => self.read_without_python(start, count),
        }
    }

    /// As [`Self::scan`], for a caller that is in Python already.
    pub fn read(
        &self,
        py: Python<'_>,
        casts: &CastFunctionSet,
        start: usize,
        count: usize,
    ) -> Result<Vector, Refusable> {
        let rows = ObjectRows {
            mask: self.mask.as_ref(),
            start,
            count,
        };
        Ok(match &self.cells {
            Cells::Text(items) => self.read_text(py, items, rows)?,
            Cells::Objects(items) => {
                let mut vector = Vector::flat(self.kind.clone(), count);
                let converter = Converter::default();
                rows.each(py, items, &mut vector, |object, vector, row| {
                    if object.is_none() {
                        vector.set_null(row);
                        return Ok(());
                    }
                    converter.write(object, vector, row)
                })?;
                verify_map_keys(&vector, count)?;
                vector
            }
            Cells::Declared(items, declared) => scan_declared(py, items, rows, declared, casts)?,
            _ => self.read_without_python(start, count)?,
        })
    }

    fn read_without_python(&self, start: usize, count: usize) -> Result<Vector, Error> {
        let mut vector = match &self.cells {
            Cells::Arrow(strings) => return strings.read(start, count),
            Cells::Codes(items, width) => self.read_codes(items, *width, start, count),
            Cells::Plain(items, dtype) => self.read_plain(items, *dtype, start, count)?,
            _ => return Err(Error::internal("a column of objects read without Python")),
        };
        if let Some(mask) = &self.mask {
            // SAFETY: the mask has a byte for every row of the column.
            unsafe { mask.apply(start, count, vector.validity_mut()) };
        }
        Ok(vector)
    }

    fn read_plain(&self, items: &Items, dtype: Dtype, start: usize, count: usize) -> Result<Vector, Error> {
        let mut vector = Vector::flat_for_overwrite(self.kind.clone(), count);
        // SAFETY (all below): the dtype gives the type of the items, and the column has the rows.
        match dtype.item {
            Item::Bool => {
                // Any byte other than zero is true for NumPy.
                for (row, slot) in vector.values_mut::<bool>()[..count].iter_mut().enumerate() {
                    *slot = unsafe { items.get::<u8>(start + row) } != 0;
                }
            }
            Item::Int8 => unsafe { copy::<i8>(items, start, count, &mut vector) },
            Item::UInt8 => unsafe { copy::<u8>(items, start, count, &mut vector) },
            Item::Int16 => unsafe { copy::<i16>(items, start, count, &mut vector) },
            Item::UInt16 => unsafe { copy::<u16>(items, start, count, &mut vector) },
            Item::Int32 => unsafe { copy::<i32>(items, start, count, &mut vector) },
            Item::UInt32 => unsafe { copy::<u32>(items, start, count, &mut vector) },
            Item::Int64 => unsafe { copy::<i64>(items, start, count, &mut vector) },
            Item::UInt64 => unsafe { copy::<u64>(items, start, count, &mut vector) },
            Item::Float32 => {
                unsafe { copy::<f32>(items, start, count, &mut vector) };
                null_where(&mut vector, count, |value: f32| value.is_nan());
            }
            Item::Float64 => {
                unsafe { copy::<f64>(items, start, count, &mut vector) };
                null_where(&mut vector, count, |value: f64| value.is_nan());
            }
            Item::DatetimeS | Item::DatetimeMs | Item::DatetimeUs | Item::DatetimeNs => {
                unsafe { copy::<i64>(items, start, count, &mut vector) };
                if dtype.zoned && dtype.item != Item::DatetimeUs {
                    to_micros(&mut vector, count, dtype.item)?;
                }
                null_where(&mut vector, count, |value: i64| value == i64::MIN);
            }
            Item::TimedeltaS | Item::TimedeltaMs | Item::TimedeltaUs | Item::TimedeltaNs => {
                Self::read_timedeltas(items, dtype.item, start, count, &mut vector);
            }
            Item::Float16 | Item::Object | Item::Category | Item::String => {
                return Err(Error::not_implemented("Unsupported pandas type"));
            }
        }
        Ok(vector)
    }

    fn read_timedeltas(items: &Items, unit: Item, start: usize, count: usize, vector: &mut Vector) {
        let mut missing = vec![0; count.div_ceil(64)];
        let slots = &mut vector.values_mut::<Interval>()[..count];
        for (row, slot) in slots.iter_mut().enumerate() {
            // SAFETY: a column of timedeltas with that many rows.
            let value = unsafe { items.get::<i64>(start + row) };
            missing[row / 64] |= u64::from(value == i64::MIN) << (row % 64);
            // The value of a masked row can be anything, so it may overflow here.
            let micros = match unit {
                Item::TimedeltaNs => value / 1000,
                Item::TimedeltaMs => value.wrapping_mul(1000),
                Item::TimedeltaS => value.wrapping_mul(1_000_000),
                _ => value,
            };
            let days = micros / Interval::MICROS_PER_DAY;
            *slot = Interval {
                months: (days / Interval::DAYS_PER_MONTH) as i32,
                days: (days % Interval::DAYS_PER_MONTH) as i32,
                micros: micros % Interval::MICROS_PER_DAY,
            };
        }
        make_null(vector.validity_mut(), count, missing);
    }

    fn read_codes(&self, items: &Items, width: CodeWidth, start: usize, count: usize) -> Vector {
        // SAFETY (all below): the width gives the type of the codes, and the column has the rows.
        let code = |row: usize| unsafe {
            match width {
                CodeWidth::One => i64::from(items.get::<i8>(start + row)),
                CodeWidth::Two => i64::from(items.get::<i16>(start + row)),
                CodeWidth::Four => i64::from(items.get::<i32>(start + row)),
                CodeWidth::Eight => items.get::<i64>(start + row),
            }
        };
        let mut vector = Vector::flat(self.kind.clone(), count);
        match self.kind.physical_type() {
            PhysicalType::UInt8 => store_codes(&mut vector, count, code, |code| code as u8),
            PhysicalType::UInt16 => store_codes(&mut vector, count, code, |code| code as u16),
            _ => store_codes(&mut vector, count, code, |code| code as u32),
        }
        vector
    }

    fn read_text(&self, py: Python<'_>, items: &Items, rows: ObjectRows<'_>) -> Result<Vector> {
        let missing = [
            NUMPY_MASKED.find_loaded(py)?,
            PANDAS_NAT.find_loaded(py)?,
            PANDAS_NA.find_loaded(py)?,
        ];
        let mut vector = Vector::flat_for_overwrite(self.kind.clone(), rows.count);
        let mut heap = StringHeap::default();
        let mut nulls = vec![0_u64; rows.count.div_ceil(64)];
        let slots = &mut vector.values_mut::<StringT>()[..rows.count];
        for (row, slot) in slots.iter_mut().enumerate() {
            // SAFETY: the column has the rows.
            let text = match unsafe { rows.borrowed(items, row) } {
                None => None,
                // SAFETY: the array holds the str, and nothing below runs Python code before the
                // bytes are copied.
                Some(text) if unsafe { ffi::PyUnicode_CheckExact(text) } != 0 => {
                    Some(heap.add(unsafe { utf8(py, text) }?))
                }
                Some(object) => {
                    // SAFETY: an object of the array, now referenced here.
                    let object = unsafe { Bound::from_borrowed_ptr(py, object) };
                    text_of(&object, &missing)?.map(|text| heap.add(text.as_bytes()))
                }
            };
            if text.is_none() {
                nulls[row / 64] |= 1 << (row % 64);
            }
            *slot = text.unwrap_or_else(|| StringT::inline(&[]));
        }
        vector.add_heap(heap);
        make_null(vector.validity_mut(), rows.count, nulls);
        Ok(vector)
    }
}

/// The text a column of objects shows an object as; None for what stands for no value.
fn text_of(object: &Bound<'_, PyAny>, missing: &[Option<Bound<'_, PyAny>>]) -> Result<Option<String>> {
    if let Ok(text) = object.cast::<PyString>() {
        return string(text).map(Some);
    }
    let is_missing = object.is_none()
        || missing.iter().flatten().any(|known| known.is(object))
        || object.cast::<PyFloat>().is_ok_and(|value| value.value().is_nan());
    if is_missing {
        Ok(None)
    } else {
        string(&object.str()?).map(Some)
    }
}

/// The UTF-8 a str holds.
///
/// # Safety
/// `text` must be a str that stays alive as long as the bytes are used.
unsafe fn utf8<'a>(py: Python<'_>, text: *mut ffi::PyObject) -> Result<&'a [u8]> {
    let mut size = 0;
    // SAFETY: guaranteed by the caller.
    let data = unsafe { ffi::PyUnicode_AsUTF8AndSize(text, &raw mut size) };
    if data.is_null() {
        // The error has to name the character that has no UTF-8.
        drop(PyErr::take(py));
        // SAFETY: as above.
        let text = unsafe { Bound::from_borrowed_ptr(py, text).cast_into_unchecked::<PyString>() };
        return Err(string(&text)
            .err()
            .unwrap_or_else(|| Error::internal("a str without its UTF-8").into()));
    }
    // SAFETY: Python gave the bytes and their number.
    Ok(unsafe { std::slice::from_raw_parts(data.cast(), size as usize) })
}

/// The rows of a column of objects that go into one vector.
#[derive(Clone, Copy)]
pub struct ObjectRows<'a> {
    pub mask: Option<&'a Mask>,
    pub start: usize,
    pub count: usize,
}

impl ObjectRows<'_> {
    /// The object of a row, which the array holds; None for a masked one, whose slot can hold
    /// anything, or no object at all.
    ///
    /// # Safety
    /// The items must be objects, and the column and its mask must have the row.
    #[inline]
    unsafe fn borrowed(&self, items: &Items, row: usize) -> Option<*mut ffi::PyObject> {
        // SAFETY: guaranteed by the caller.
        unsafe {
            if self.mask.is_some_and(|mask| mask.is_masked(self.start + row)) {
                return None;
            }
            let object = items.get::<*mut ffi::PyObject>(self.start + row);
            (!object.is_null()).then_some(object)
        }
    }

    /// Calls `write` for each row the mask leaves, and makes the others NULL.
    pub fn each<'py, E>(
        self,
        py: Python<'py>,
        items: &Items,
        vector: &mut Vector,
        mut write: impl FnMut(&Bound<'py, PyAny>, &mut Vector, usize) -> Result<(), E>,
    ) -> Result<(), E> {
        for row in 0..self.count {
            // SAFETY: the column and its mask have the rows. The reference is taken before anything
            // runs Python, which could let another thread replace the object and free it.
            match unsafe { self.borrowed(items, row) } {
                Some(object) => write(&unsafe { Bound::from_borrowed_ptr(py, object) }, vector, row)?,
                None => vector.set_null(row),
            }
        }
        Ok(())
    }
}

/// # Safety
/// `T` must be the type of the items, and the array must have the rows.
unsafe fn copy<T: NativeType + Copy>(items: &Items, start: usize, count: usize, vector: &mut Vector) {
    // SAFETY: guaranteed by the caller.
    unsafe { items.copy_to(start, &mut vector.values_mut::<T>()[..count]) };
}

/// Makes the rows of `values` NULL whose value `is_missing`.
fn null_where<T: NativeType + Copy>(vector: &mut Vector, count: usize, is_missing: impl Fn(T) -> bool) {
    let missing = missing_rows(&vector.values::<T>()[..count], |value| is_missing(*value));
    make_null(vector.validity_mut(), count, missing);
}

/// The rows `is_missing` holds for, as a bit each in words of 64 rows.
pub fn missing_rows<T>(rows: &[T], is_missing: impl Fn(&T) -> bool) -> Vec<u64> {
    let byte = |rows: &[T]| {
        let mut flags = [0; 8];
        for (flag, row) in flags.iter_mut().zip(rows) {
            *flag = u8::from(is_missing(row));
        }
        // Moves the flag of each byte to its bit of the highest byte.
        u64::from_le_bytes(flags).wrapping_mul(0x0102_0408_1020_4080) >> 56
    };
    let word = |rows: &[T]| {
        let bytes = rows.chunks(8).map(byte).enumerate();
        bytes.fold(0, |word, (index, byte)| word | byte << (8 * index))
    };
    rows.chunks(64).map(word).collect()
}

pub fn make_null(validity: &mut ValidityMask, count: usize, missing: Vec<u64>) {
    if missing.iter().all(|word| *word == 0) {
        return;
    }
    for (valid, missing) in validity.ensure_writable(count).iter_mut().zip(missing) {
        *valid &= !missing;
    }
}

/// Datetimes with a time zone come in any unit, where the engine's type has microseconds.
fn to_micros(vector: &mut Vector, count: usize, unit: Item) -> Result<(), Error> {
    for value in &mut vector.values_mut::<i64>()[..count] {
        // Not a time, and the infinities.
        if *value == i64::MIN || !Timestamp::is_finite_raw(*value) {
            continue;
        }
        *value = match unit {
            Item::DatetimeNs => Timestamp::from_epoch_nanoseconds(*value),
            Item::DatetimeMs => Timestamp::try_from_epoch_ms(*value)?,
            _ => Timestamp::try_from_epoch_seconds(*value)?,
        }
        .0;
    }
    Ok(())
}

fn store_codes<T: NativeType>(
    vector: &mut Vector,
    count: usize,
    code: impl Fn(usize) -> i64,
    narrow: impl Fn(i64) -> T,
) {
    let mut missing = vec![0; count.div_ceil(64)];
    for (row, slot) in vector.values_mut::<T>()[..count].iter_mut().enumerate() {
        match code(row) {
            -1 => missing[row / 64] |= 1 << (row % 64),
            code => *slot = narrow(code),
        }
    }
    make_null(vector.validity_mut(), count, missing);
}

/// A MAP's keys must be unique at every depth; neither writing one into its vector nor the cast of
/// a STRUCT, as of a dict whose keys collapse into one, checks them.
pub fn verify_map_keys(vector: &Vector, count: usize) -> Result<(), Error> {
    match vector.logical_type().id() {
        Id::Map | Id::List => {
            let Some((child, size)) = vector.list_child() else {
                return Ok(());
            };
            if vector.logical_type().id() == Id::Map
                && let Some([keys, _]) = child.struct_children()
            {
                let entries: &[ListEntry] = &vector.values::<ListEntry>()[..count];
                roastedduck_function::cast::check_map_keys(keys, entries, vector.validity())?;
            }
            verify_map_keys(child, size)
        }
        Id::Array => match vector.array_child() {
            Some(child) => {
                let size = vector
                    .logical_type()
                    .array_child()
                    .map_or(0, |(_, size)| size as usize);
                verify_map_keys(child, count * size)
            }
            None => Ok(()),
        },
        _ => vector
            .struct_children()
            .unwrap_or_default()
            .iter()
            .try_for_each(|child| verify_map_keys(child, count)),
    }
}
