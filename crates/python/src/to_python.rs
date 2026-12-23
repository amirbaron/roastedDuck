//! Values of the engine as Python objects.

use crate::error::{Result, invalid_input};
use crate::python::{self, text, text_value};
use pyo3::exceptions::{PyKeyError, PyOverflowError};
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList, PyString, PyTuple};
use roastedduck_common::{Error, byte_format};
use roastedduck_types::variant::VariantAccess;
use roastedduck_types::variant_vector::VariantVectorView;
use roastedduck_types::{
    Date, Interval, ListEntry, LogicalType, LogicalTypeId as Id, NativeType, PhysicalType, StringT, Time,
    TimeTz, Timestamp, Uuid, Value, Vector,
};
use smallvec::SmallVec;
use std::cell::OnceCell;

/// The rows of a vector to read, in order.
#[derive(Clone, Copy)]
enum Rows<'a> {
    Range(usize, usize),
    List(&'a [usize]),
}

impl Rows<'_> {
    fn len(self) -> usize {
        match self {
            Self::Range(start, end) => end - start,
            Self::List(rows) => rows.len(),
        }
    }

    fn get(self, index: usize) -> usize {
        match self {
            Self::Range(start, _) => start + index,
            Self::List(rows) => rows[index],
        }
    }

    fn iter(self) -> impl Iterator<Item = usize> {
        (0..self.len()).map(move |index| self.get(index))
    }
}

/// Reads the values of one result, whose TIMESTAMPTZ values are shown in one time zone.
pub struct Reader<'a, 'py> {
    py: Python<'py>,
    time_zone: &'a str,
    zone: OnceCell<Bound<'py, PyAny>>,
}

/// A row is often read alone, which should not allocate.
type Objects<'py> = SmallVec<[Bound<'py, PyAny>; 1]>;

impl<'a, 'py> Reader<'a, 'py> {
    pub fn py(&self) -> Python<'py> {
        self.py
    }

    pub fn new(py: Python<'py>, time_zone: &'a str) -> Self {
        Self {
            py,
            time_zone,
            zone: OnceCell::new(),
        }
    }

    pub fn value(&self, value: &Value) -> Result<Bound<'py, PyAny>> {
        self.row(&Vector::constant(value)?, 0)
    }

    pub fn row(&self, vector: &Vector, row: usize) -> Result<Bound<'py, PyAny>> {
        let mut objects = self.read(vector, Rows::Range(row, row + 1))?;
        Ok(objects.remove(0))
    }

    /// The values of the rows `start..end`.
    pub fn rows(&self, vector: &Vector, start: usize, end: usize) -> Result<Objects<'py>> {
        self.read(vector, Rows::Range(start, end))
    }

    fn read(&self, vector: &Vector, rows: Rows<'_>) -> Result<Objects<'py>> {
        let py = self.py;
        match vector.logical_type().id() {
            Id::SqlNull => Ok(rows.iter().map(|_| self.none()).collect()),
            Id::Boolean => self.each(vector, rows, |value: bool, _| self.object(value)),
            Id::TinyInt => self.each(vector, rows, |value: i8, _| self.object(value)),
            Id::SmallInt => self.each(vector, rows, |value: i16, _| self.object(value)),
            Id::Integer => self.each(vector, rows, |value: i32, _| self.object(value)),
            Id::BigInt => self.each(vector, rows, |value: i64, _| self.object(value)),
            Id::UTinyInt => self.each(vector, rows, |value: u8, _| self.object(value)),
            Id::USmallInt => self.each(vector, rows, |value: u16, _| self.object(value)),
            Id::UInteger => self.each(vector, rows, |value: u32, _| self.object(value)),
            Id::UBigInt => self.each(vector, rows, |value: u64, _| self.object(value)),
            Id::HugeInt => self.each(vector, rows, |value: i128, _| self.object(value)),
            Id::UHugeInt => self.each(vector, rows, |value: u128, _| self.object(value)),
            Id::Float => self.each(vector, rows, |value: f32, _| self.object(value)),
            Id::Double => self.each(vector, rows, |value: f64, _| self.object(value)),
            Id::Varchar => self.each(vector, rows, |value: StringT, _| {
                Ok(text_value(py, vector.string_value(&value))?.into_any())
            }),
            Id::Blob | Id::Geometry => self.each(vector, rows, |value: StringT, _| {
                Ok(PyBytes::new(py, vector.string_value(&value)).into_any())
            }),
            Id::Decimal => {
                let class = python::DECIMAL.get(py)?;
                self.each_row(
                    vector,
                    rows,
                    |row| Ok(class.call1((self.as_text(vector, row)?,))?),
                )
            }
            Id::Uuid => {
                let class = python::UUID.get(py)?;
                let mut out = Vec::with_capacity(36);
                self.each(vector, rows, |value: Uuid, _| {
                    out.clear();
                    value.write_to(&mut out);
                    Ok(class.call1((text(py, &out)?,))?)
                })
            }
            Id::Bit | Id::Bignum => self.each_row(vector, rows, |row| self.as_text(vector, row)),
            Id::Enum => self.enums(vector, rows),
            Id::Date => self.dates(vector, rows),
            Id::Time | Id::TimeNs => {
                let nanos = vector.logical_type().id() == Id::TimeNs;
                self.each(vector, rows, |value: i64, row| {
                    let time = Time(if nanos { value / 1000 } else { value });
                    self.time(time, None)?
                        .map_or_else(|| self.as_text(vector, row), Ok)
                })
            }
            Id::TimeTz => self.times_with_offset(vector, rows),
            Id::Timestamp
            | Id::TimestampSec
            | Id::TimestampMs
            | Id::TimestampNs
            | Id::TimestampTz
            | Id::TimestampTzNs => self.timestamps(vector, rows),
            Id::Interval => self.intervals(vector, rows),
            Id::List => self.lists(vector, rows),
            Id::Array => self.arrays(vector, rows),
            Id::Struct | Id::Tuple => self.structs(vector, rows),
            Id::Map => self.maps(vector, rows),
            Id::Union => self.unions(vector, rows),
            Id::Variant => {
                let view = VariantVectorView::new(vector)?;
                self.each_row(vector, rows, |row| match view.row(row) {
                    Some(variant) => self.value(&variant.to_sql_value(0)?),
                    None => Ok(self.none()),
                })
            }
            _ => self.each_row(vector, rows, |_| Err(unsupported(vector.logical_type()))),
        }
    }

    fn none(&self) -> Bound<'py, PyAny> {
        self.py.None().into_bound(self.py)
    }

    fn object<T: IntoPyObject<'py>>(&self, value: T) -> Result<Bound<'py, PyAny>> {
        crate::function::returned(self.py, value)
    }

    fn as_text(&self, vector: &Vector, row: usize) -> Result<Bound<'py, PyAny>> {
        Ok(text(self.py, &vector.get_value(row).to_varchar_bytes()?)?.into_any())
    }

    /// Reads each row that is not NULL from its native value.
    fn each<T: NativeType>(
        &self,
        vector: &Vector,
        rows: Rows<'_>,
        mut read: impl FnMut(T, usize) -> Result<Bound<'py, PyAny>>,
    ) -> Result<Objects<'py>> {
        let view = vector.unified::<T>();
        let mut objects = Objects::with_capacity(rows.len());
        for row in rows.iter() {
            objects.push(match view.get(row) {
                Some(value) => read(value, row)?,
                None => self.none(),
            });
        }
        Ok(objects)
    }

    fn each_row(
        &self,
        vector: &Vector,
        rows: Rows<'_>,
        mut read: impl FnMut(usize) -> Result<Bound<'py, PyAny>>,
    ) -> Result<Objects<'py>> {
        rows.iter()
            .map(|row| {
                if vector.is_null(row) {
                    Ok(self.none())
                } else {
                    read(row)
                }
            })
            .collect()
    }

    fn enums(&self, vector: &Vector, rows: Rows<'_>) -> Result<Objects<'py>> {
        let names = vector.logical_type().enum_values().unwrap_or_default();
        let mut known: Vec<Option<Bound<'py, PyAny>>> = vec![None; names.len()];
        let mut name = |index: usize| -> Result<Bound<'py, PyAny>> {
            let slot = known
                .get_mut(index)
                .ok_or_else(|| Error::internal("An ENUM value is not in its type"))?;
            Ok(match slot {
                Some(name) => name.clone(),
                None => slot.insert(text(self.py, &names[index])?.into_any()).clone(),
            })
        };
        match vector.logical_type().physical_type() {
            PhysicalType::UInt8 => self.each(vector, rows, |index: u8, _| name(index.into())),
            PhysicalType::UInt16 => self.each(vector, rows, |index: u16, _| name(index.into())),
            _ => self.each(vector, rows, |index: u32, _| name(index as usize)),
        }
    }

    fn dates(&self, vector: &Vector, rows: Rows<'_>) -> Result<Objects<'py>> {
        let class = python::DATE.get(self.py)?;
        self.each(vector, rows, |date: Date, row| {
            if !date.is_finite() {
                return Ok(class.getattr(bound_name(self.py, date == Date::INFINITY))?);
            }
            let (year, month, day) = date.to_ymd();
            if !is_python_year(year) {
                return self.as_text(vector, row);
            }
            from_state(
                &class,
                &[(year >> 8) as u8, year as u8, month as u8, day as u8],
                None,
            )
        })
    }

    /// None for a time Python's `time` does not hold: it stops at 23:59:59.999999, and a TIME
    /// from Arrow may be any count of microseconds.
    fn time(&self, time: Time, zone: Option<&Bound<'py, PyAny>>) -> Result<Option<Bound<'py, PyAny>>> {
        if !(0..Interval::MICROS_PER_DAY).contains(&time.0) {
            return Ok(None);
        }
        let (hour, minute, second, micros) = time.to_hms_micros();
        let state = [
            hour as u8,
            minute as u8,
            second as u8,
            (micros >> 16) as u8,
            (micros >> 8) as u8,
            micros as u8,
        ];
        from_state(&python::TIME.get(self.py)?, &state, zone).map(Some)
    }

    fn times_with_offset(&self, vector: &Vector, rows: Rows<'_>) -> Result<Objects<'py>> {
        let py = self.py;
        // Neighbours mostly have the same offset.
        let mut last: Option<(i32, Bound<'py, PyAny>)> = None;
        self.each(vector, rows, |value: TimeTz, row| {
            let offset = value.offset();
            let zone = match last.take() {
                Some((known, zone)) if known == offset => zone,
                _ => {
                    let offset = python::TIMEDELTA.get(py)?.call1((0, offset))?;
                    python::TIMEZONE.get(py)?.call1((offset,))?
                }
            };
            let time = self.time(value.time(), Some(&zone))?;
            last = Some((offset, zone));
            time.map_or_else(|| self.as_text(vector, row), Ok)
        })
    }

    fn timestamps(&self, vector: &Vector, rows: Rows<'_>) -> Result<Objects<'py>> {
        let py = self.py;
        let class = python::DATETIME.get(py)?;
        let id = vector.logical_type().id();
        let zoned = matches!(id, Id::TimestampTz | Id::TimestampTzNs);
        self.each(vector, rows, |raw: i64, row| {
            if !Timestamp::is_finite_raw(raw) {
                return Ok(class.getattr(bound_name(py, raw > 0))?);
            }
            let timestamp = match id {
                Id::TimestampSec => Timestamp::try_from_epoch_seconds(raw)?,
                Id::TimestampMs => Timestamp::try_from_epoch_ms(raw)?,
                Id::TimestampNs | Id::TimestampTzNs => Timestamp::from_epoch_nanoseconds(raw),
                _ => Timestamp(raw),
            };
            let (year, month, day) = timestamp.to_date().to_ymd();
            if !is_python_year(year) {
                return self.as_text(vector, row);
            }
            let (hour, minute, second, micros) = timestamp.to_time().to_hms_micros();
            let state = [
                (year >> 8) as u8,
                year as u8,
                month as u8,
                day as u8,
                hour as u8,
                minute as u8,
                second as u8,
                (micros >> 16) as u8,
                (micros >> 8) as u8,
                micros as u8,
            ];
            if !zoned {
                return from_state(&class, &state, None);
            }
            let zone = self.zone()?;
            let utc = from_state(&class, &state, Some(&python::UTC.get(py)?))?;
            match utc.call_method1(intern!(py, "astimezone"), (zone,)) {
                Ok(value) => Ok(value),
                // The local wall time can leave Python's years while the UTC instant is inside.
                Err(error) if error.is_instance_of::<PyOverflowError>(py) => self.as_text(vector, row),
                Err(error) => Err(error.into()),
            }
        })
    }

    fn zone(&self) -> Result<&Bound<'py, PyAny>> {
        if let Some(zone) = self.zone.get() {
            return Ok(zone);
        }
        match python::ZONE_INFO.get(self.py)?.call1((self.time_zone,)) {
            Ok(zone) => Ok(self.zone.get_or_init(|| zone)),
            Err(error) if error.is_instance_of::<PyKeyError>(self.py) => Err(invalid_input(format!(
                "Time zone '{}' is not available to Python's zoneinfo. Install the 'tzdata' package, or SET TimeZone to a name the IANA database has.",
                self.time_zone
            ))),
            Err(error) => Err(error.into()),
        }
    }

    fn intervals(&self, vector: &Vector, rows: Rows<'_>) -> Result<Objects<'py>> {
        let class = python::TIMEDELTA.get(self.py)?;
        self.each(vector, rows, |value: Interval, _| {
            let days = 30 * i64::from(value.months) + i64::from(value.days);
            Ok(class.call1((days, 0, value.micros))?)
        })
    }

    fn lists(&self, vector: &Vector, rows: Rows<'_>) -> Result<Objects<'py>> {
        let (child, _) = vector.list_child().ok_or_else(malformed)?;
        self.each(vector, rows, |entry: ListEntry, _| {
            let range = entry.range();
            let items = self.read(child, Rows::Range(range.start, range.end))?;
            Ok(PyList::new(self.py, items)?.into_any())
        })
    }

    fn arrays(&self, vector: &Vector, rows: Rows<'_>) -> Result<Objects<'py>> {
        let child = vector.array_child().ok_or_else(malformed)?;
        let size = vector
            .logical_type()
            .array_child()
            .map_or(0, |(_, size)| size as usize);
        let slots = vector.sel();
        self.each_row(vector, rows, |row| {
            let start = slots.slot(row) * size;
            let items = self.read(child, Rows::Range(start, start + size))?;
            Ok(PyTuple::new(self.py, items)?.into_any())
        })
    }

    /// Splits the rows into the slots of those that are not NULL and a function that puts the
    /// objects made of them back in place.
    fn valid_slots(vector: &Vector, rows: Rows<'_>) -> Vec<usize> {
        let slots = vector.sel();
        rows.iter()
            .filter(|&row| !vector.is_null(row))
            .map(|row| slots.slot(row))
            .collect()
    }

    fn structs(&self, vector: &Vector, rows: Rows<'_>) -> Result<Objects<'py>> {
        let py = self.py;
        let children = vector.struct_children().ok_or_else(malformed)?;
        let slots = Self::valid_slots(vector, rows);
        let mut fields = children
            .iter()
            .map(|child| Ok(self.read(child, Rows::List(&slots))?.into_iter()))
            .collect::<Result<Vec<_>>>()?;
        let mut next = move || fields.iter_mut().filter_map(Iterator::next).collect::<Vec<_>>();
        if vector.logical_type().is_unnamed_struct() {
            return self.each_row(vector, rows, |_| Ok(PyTuple::new(py, next())?.into_any()));
        }
        let names = vector
            .logical_type()
            .struct_children()
            .unwrap_or_default()
            .iter()
            .map(|(name, _)| text(py, name))
            .collect::<PyResult<Vec<Bound<'_, PyString>>>>()?;
        self.each_row(vector, rows, |_| {
            let object = PyDict::new(py);
            for (name, value) in names.iter().zip(next()) {
                object.set_item(name, value)?;
            }
            Ok(object.into_any())
        })
    }

    fn maps(&self, vector: &Vector, rows: Rows<'_>) -> Result<Objects<'py>> {
        let py = self.py;
        let (entries, _) = vector.list_child().ok_or_else(malformed)?;
        let Some([keys, values]) = entries.struct_children() else {
            return Err(malformed());
        };
        let slots = entries.sel();
        self.each(vector, rows, |entry: ListEntry, _| {
            let hashable = is_hashable(keys.logical_type())?;
            let rows: Vec<_> = entry.range().map(|row| slots.slot(row)).collect();
            let keys = self.read(keys, Rows::List(&rows))?;
            let values = self.read(values, Rows::List(&rows))?;
            let object = PyDict::new(py);
            if hashable {
                for (key, value) in keys.into_iter().zip(values) {
                    object.set_item(key, value)?;
                }
            } else {
                object.set_item(intern!(py, "key"), PyList::new(py, keys)?)?;
                object.set_item(intern!(py, "value"), PyList::new(py, values)?)?;
            }
            Ok(object.into_any())
        })
    }

    fn unions(&self, vector: &Vector, rows: Rows<'_>) -> Result<Objects<'py>> {
        let Some([tags, members @ ..]) = vector.struct_children() else {
            return Err(malformed());
        };
        let slots = vector.sel();
        self.each_row(vector, rows, |row| {
            let slot = slots.slot(row);
            let tag = tags.unified::<u8>().get(slot).ok_or_else(malformed)?;
            self.row(members.get(usize::from(tag)).ok_or_else(malformed)?, slot)
        })
    }
}

fn malformed() -> crate::error::Failure {
    Error::internal("A nested vector lacks the children of its type").into()
}

fn unsupported(kind: &LogicalType) -> crate::error::Failure {
    Error::not_implemented(byte_format!("Unsupported type: \"{}\"", kind.to_bytes())).into()
}

fn is_python_year(year: i32) -> bool {
    (1..=9999).contains(&year)
}

/// The attribute that stands for an infinite date or timestamp.
fn bound_name(py: Python<'_>, positive: bool) -> &Bound<'_, PyString> {
    if positive {
        intern!(py, "max")
    } else {
        intern!(py, "min")
    }
}

/// `datetime`, `date` and `time` accept their pickle state as the first argument, which costs
/// less than half of the form with one argument per field, and the first and last a time zone
/// after it.
fn from_state<'py>(
    class: &Bound<'py, PyAny>,
    state: &[u8],
    zone: Option<&Bound<'py, PyAny>>,
) -> Result<Bound<'py, PyAny>> {
    let state = PyBytes::new(class.py(), state);
    Ok(match zone {
        Some(zone) => class.call1((state, zone))?,
        None => class.call1((state,))?,
    })
}

/// Whether the keys of a MAP can be the keys of a dict.
fn is_hashable(kind: &LogicalType) -> Result<bool> {
    Ok(match kind.id() {
        Id::Boolean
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
        | Id::Enum
        | Id::Varchar
        | Id::Blob
        | Id::Bit
        | Id::Timestamp
        | Id::TimestampMs
        | Id::TimestampNs
        | Id::TimestampSec
        | Id::TimestampTz
        | Id::TimestampTzNs
        | Id::TimeTz
        | Id::Time
        | Id::Date
        | Id::Uuid
        | Id::Interval
        | Id::Geometry
        | Id::SqlNull => true,
        Id::List | Id::Array | Id::Map | Id::Variant | Id::Struct | Id::Tuple => false,
        Id::Union => {
            for (_, member) in kind.union_members().unwrap_or_default() {
                if !is_hashable(member)? {
                    return Ok(false);
                }
            }
            true
        }
        _ => return Err(unsupported(kind)),
    })
}
