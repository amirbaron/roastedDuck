//! Python objects as values of the engine.

pub mod decimal;
mod dict;
pub mod numpy_scalar;
pub mod temporal;

use crate::error::{Failure, Result, invalid_input};
use crate::python::{self, string};
use crate::sqltype;
use numpy_scalar::Plain;

use pyo3::exceptions::PyValueError;
use pyo3::ffi;
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::{
    PyBool, PyByteArray, PyBytes, PyDict, PyFloat, PyInt, PyList, PyMemoryView, PyString, PyTuple,
};
use roastedduck_common::{Error, ErrorKind, byte_format};
use roastedduck_function::cast::ValueCast;
use roastedduck_types::{
    Date, ListEntry, LogicalType, LogicalTypeId as Id, StringT, Time, Timestamp, Uuid, Value, Vector,
};

/// The engine's cast with the settings of a connection.
pub type Cast<'a> = &'a dyn Fn(&Value, &LogicalType) -> Result<Value, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    None,
    Bool,
    Integer,
    Float,
    String,
    Decimal,
    Uuid,
    Datetime,
    Time,
    Date,
    Timedelta,
    ByteArray,
    MemoryView,
    Bytes,
    List,
    Tuple,
    Dict,
    NdArray,
    NdDatetime,
    Value,
    Other,
}

impl Kind {
    pub fn of(object: &Bound<'_, PyAny>) -> Result<Self> {
        let py = object.py();
        // `pandas.NaT` is a datetime, so it is looked for before those.
        Ok(if object.is_none() {
            Self::None
        } else if object.is_instance_of::<PyBool>() {
            Self::Bool
        } else if object.is_instance_of::<PyInt>() {
            Self::Integer
        } else if object.is_instance_of::<PyFloat>() {
            Self::Float
        } else if object.is_instance_of::<PyString>() {
            Self::String
        } else if python::PANDAS_NAT.is(object)? || python::PANDAS_NA.is(object)? {
            Self::None
        } else if python::DECIMAL.has_instance(object)? {
            Self::Decimal
        } else if python::UUID.has_instance(object)? {
            Self::Uuid
        } else if object.is_instance(&python::DATETIME.get(py)?)? {
            Self::Datetime
        } else if object.is_instance(&python::TIME.get(py)?)? {
            Self::Time
        } else if object.is_instance(&python::DATE.get(py)?)? {
            Self::Date
        } else if object.is_instance(&python::TIMEDELTA.get(py)?)? {
            Self::Timedelta
        } else if object.is_instance_of::<PyByteArray>() {
            Self::ByteArray
        } else if object.is_instance_of::<PyMemoryView>() {
            Self::MemoryView
        } else if object.is_instance_of::<PyBytes>() {
            Self::Bytes
        } else if object.is_instance_of::<PyList>() {
            Self::List
        } else if object.is_instance_of::<PyTuple>() {
            Self::Tuple
        } else if object.is_instance_of::<PyDict>() {
            Self::Dict
        } else if python::NUMPY_MASKED.is(object)? {
            Self::None
        } else if python::NUMPY_NDARRAY.has_loaded_instance(object)? {
            Self::NdArray
        } else if python::NUMPY_DATETIME64.has_loaded_instance(object)? {
            Self::NdDatetime
        } else if python::DUCKDB_VALUE.has_loaded_instance(object)? {
            Self::Value
        } else {
            Self::Other
        })
    }
}

/// An integer in the narrowest form the engine has for it.
#[derive(Clone, Copy, Debug)]
pub enum Integer {
    Signed(i64),
    Unsigned(u64),
    Huge(i128),
    UnsignedHuge(u128),
}

impl Integer {
    /// None when 128 bits do not hold the value.
    pub fn read(object: &Bound<'_, PyAny>) -> Result<Option<Self>> {
        let py = object.py();
        let mut overflow = 0;
        // SAFETY: an int and the attached thread.
        let value = unsafe { ffi::PyLong_AsLongLongAndOverflow(object.as_ptr(), &raw mut overflow) };
        if overflow == 0 {
            if value == -1
                && let Some(_error) = PyErr::take(py)
            {
                return Err(invalid_input(
                    "An error occurred attempting to convert a python integer",
                ));
            }
            return Ok(Some(Self::Signed(value)));
        }
        let _ = PyErr::take(py);
        let exact = exact_integer(object)?;
        Ok(if let Ok(value) = exact.extract::<u64>() {
            Some(Self::Unsigned(value))
        } else if let Ok(value) = exact.extract::<i128>() {
            Some(Self::Huge(value))
        } else {
            exact.extract::<u128>().ok().map(Self::UnsignedHuge)
        })
    }

    fn to_value(self) -> Value {
        match self {
            Self::Signed(value) => i32::try_from(value).map_or_else(|_| Value::bigint(value), Value::integer),
            Self::Unsigned(value) => Value::ubigint(value),
            Self::Huge(value) => Value::hugeint(value),
            Self::UnsignedHuge(value) => Value::uhugeint(value),
        }
    }

    /// The type of the value it becomes without a target.
    pub fn logical_type(self) -> LogicalType {
        self.to_value().logical_type().clone()
    }
}

/// The int with the stored value of an instance of a subclass, which may override every operator.
fn exact_integer<'py>(object: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let py = object.py();
    py.get_type::<PyInt>()
        .getattr(intern!(py, "__index__"))?
        .call1((object,))
}

fn too_large(object: &Bound<'_, PyAny>) -> Failure {
    let py = object.py();
    match exact_integer(object).and_then(|value| value.repr()) {
        Ok(digits) => invalid_input(format!(
            "Python integer too large for 128-bit integer type: {digits}"
        )),
        // Python's limit on the number of digits it prints.
        Err(error) if error.is_instance_of::<PyValueError>(py) => {
            invalid_input("Python integer too large for 128-bit integer type")
        }
        Err(error) => error.into(),
    }
}

/// How Python objects are converted.
#[derive(Clone, Copy)]
pub struct Converter<'a> {
    pub cast: Option<Cast<'a>>,
    pub nan_as_null: bool,
}

impl Default for Converter<'_> {
    fn default() -> Self {
        Self {
            cast: None,
            nan_as_null: true,
        }
    }
}

/// Marks a target that a declared scan builds from the type of a column, as opposed to the type
/// itself: a dict for a shaped STRUCT takes its own keys, as without a target; a shaped MAP casts
/// each key and value whose type has no children with the connection's settings; and a shaped
/// timestamp keeps the nanoseconds a cell has.
const SHAPE_ALIAS: &str = "duckdb_py_shape";

pub fn as_shape(kind: LogicalType) -> LogicalType {
    kind.with_alias(SHAPE_ALIAS)
}

pub fn is_shape(kind: &LogicalType) -> bool {
    kind.alias()
        .is_some_and(|alias| alias.as_bytes() == SHAPE_ALIAS.as_bytes())
}

pub fn is_list_like(object: &Bound<'_, PyAny>) -> Result<bool> {
    if object.is_instance_of::<PyList>() || object.is_instance_of::<PyTuple>() {
        return Ok(true);
    }
    // An array of no dimensions holds a single value.
    Ok(python::NUMPY_NDARRAY.has_loaded_instance(object)? && object.getattr("ndim")?.extract::<usize>()? > 0)
}

pub use dict::{entries, has_map_format, mixes_list_and_value};

fn max_type(left: &LogicalType, right: &LogicalType) -> LogicalType {
    LogicalType::force_max_logical_type(left, right)
}

/// The engine's default cast, but a UNION target takes the first member that fits: the engine
/// refuses a UNION with several members of one type.
fn cast_to(value: Value, target: &LogicalType) -> Result<Value> {
    if value.logical_type() == target {
        return Ok(value);
    }
    if target.id() != Id::Union {
        return Ok(value.default_cast_as(target)?);
    }
    let members = target.union_members().unwrap_or_default();
    if let Some(tag) = members
        .iter()
        .position(|(_, member)| member == value.logical_type())
    {
        return Ok(Value::union_value(target.clone(), tag as u8, value));
    }
    for (tag, (_, member)) in members.iter().enumerate() {
        if let Ok(candidate) = value.try_cast(member) {
            return Ok(Value::union_value(target.clone(), tag as u8, candidate));
        }
    }
    Err(Error::conversion(byte_format!(
        "Could not convert value of type {} to {}",
        value.logical_type().to_bytes(),
        target.to_bytes()
    ))
    .into())
}

fn list_of(values: Vec<Value>, element: &LogicalType) -> Result<Vec<Value>> {
    values
        .into_iter()
        .map(|value| Ok(value.default_cast_as(element)?))
        .collect()
}

fn blob(bytes: &[u8], target: &LogicalType) -> Result<Value> {
    match target.id() {
        Id::Unknown | Id::Blob => Ok(Value::blob(bytes)),
        Id::Bit => {
            let mut packed = Vec::new();
            roastedduck_types::bit::parse_text(bytes, &mut packed).map_err(Error::conversion)?;
            Ok(Value::bytes(LogicalType::BIT, &packed))
        }
        _ => Err(Error::conversion(byte_format!(
            "Could not convert 'bytes' to type {}",
            target.to_bytes()
        ))
        .into()),
    }
}

/// The bytes of a `bytes`, `bytearray` or contiguous `memoryview`.
fn bytes_of(object: &Bound<'_, PyAny>, kind: Kind) -> Result<Vec<u8>> {
    Ok(match kind {
        Kind::Bytes => object.cast::<PyBytes>()?.as_bytes().to_vec(),
        Kind::ByteArray => object.cast::<PyByteArray>()?.to_vec(),
        _ => contiguous(object)?,
    })
}

fn contiguous(object: &Bound<'_, PyAny>) -> Result<Vec<u8>> {
    struct View(ffi::Py_buffer);
    impl Drop for View {
        fn drop(&mut self) {
            // SAFETY: filled by the call below, on a thread that holds the GIL.
            unsafe { ffi::PyBuffer_Release(&raw mut self.0) };
        }
    }
    let mut view = std::mem::MaybeUninit::zeroed();
    // SAFETY: a live object and room for the view, which is only used when the call succeeds.
    let view = unsafe {
        if ffi::PyObject_GetBuffer(object.as_ptr(), view.as_mut_ptr(), ffi::PyBUF_SIMPLE) != 0 {
            return Err(PyErr::fetch(object.py()).into());
        }
        View(view.assume_init())
    };
    if view.0.len == 0 {
        return Ok(Vec::new());
    }
    // SAFETY: a simple buffer is that many contiguous bytes.
    Ok(unsafe { std::slice::from_raw_parts(view.0.buf.cast::<u8>(), view.0.len as usize) }.to_vec())
}

fn unsupported(object: &Bound<'_, PyAny>) -> Failure {
    match object.get_type().str() {
        Ok(name) => Error::not_implemented(format!(
            "Unable to transform python value of type '{name}' to DuckDB LogicalType"
        ))
        .into(),
        Err(error) => error.into(),
    }
}

/// The type of a `duckdb.Value`.
pub fn declared_type(object: &Bound<'_, PyAny>) -> Result<LogicalType> {
    let kind = object.getattr("type")?;
    match sqltype::try_resolve(&kind)? {
        Some(found) => Ok(found),
        None => Err(invalid_input(format!(
            "The 'type' of a Value should be of type DuckDBPyType, not '{}'",
            kind.get_type().str()?
        ))),
    }
}

impl Converter<'_> {
    /// The value of an object for a target, or the value of its own type for UNKNOWN. The target
    /// is a wish: a bool, a date or a decimal comes back as what it is.
    pub fn value(&self, object: &Bound<'_, PyAny>, target: &LogicalType) -> Result<Value> {
        if target.id() != Id::Unknown && is_shape(target) {
            self.shaped(object, target)
        } else {
            self.convert(object, target)
        }
    }

    /// A shape of no children marks a timestamp; one of a container takes only the objects it is
    /// for, so that a scalar inside a container meets the engine's cast as at the top.
    fn shaped(&self, object: &Bound<'_, PyAny>, shape: &LogicalType) -> Result<Value> {
        let takes = match shape.id() {
            Id::Map | Id::Struct | Id::Tuple => object.is_instance_of::<PyDict>(),
            Id::List | Id::Array => is_list_like(object)?,
            Id::Union => false,
            _ => return self.timestamp(object, shape),
        };
        if takes {
            self.convert(object, shape)
        } else {
            self.convert(object, &LogicalType::UNKNOWN)
        }
    }

    /// The value for a timestamp type, converted without a target but with the nanoseconds of a
    /// pandas `Timestamp` or a `datetime64`, which a coarser unit takes through the engine's cast.
    pub fn timestamp(&self, object: &Bound<'_, PyAny>, target: &LogicalType) -> Result<Value> {
        let zoned = target.id() == Id::TimestampTzNs;
        if (zoned || target.id() == Id::TimestampNs)
            && let Some(nanos) = timestamp_nanoseconds(object, zoned)?
        {
            return Ok(if zoned {
                Value::timestamp_tz_ns(nanos)
            } else {
                Value::timestamp_ns(nanos)
            });
        }
        match numpy_scalar::plain(object)? {
            Plain::Object(object) => self.value(&object, &LogicalType::UNKNOWN),
            Plain::Nanoseconds(nanos) => Ok(Value::timestamp_ns(nanos)),
        }
    }

    fn convert(&self, object: &Bound<'_, PyAny>, target: &LogicalType) -> Result<Value> {
        let py = object.py();
        let unknown = target.id() == Id::Unknown;
        let kind = Kind::of(object)?;
        match kind {
            Kind::None => Ok(Value::null(LogicalType::SQLNULL)),
            Kind::Bool => Ok(Value::boolean(object.extract()?)),
            Kind::Integer => Self::integer(object, target),
            Kind::Float => {
                let value = object.extract::<f64>()?;
                if self.nan_as_null && value.is_nan() {
                    return Ok(Value::null(LogicalType::SQLNULL));
                }
                match target.id() {
                    Id::Unknown | Id::Double => Ok(Value::double(value)),
                    Id::Float => Ok(Value::float(value as f32)),
                    Id::Decimal => Err(Error::conversion(byte_format!(
                        "Can't losslessly convert from object of float to type {}",
                        target.to_bytes()
                    ))
                    .into()),
                    _ => cast_to(Value::double(value), target),
                }
            }
            Kind::String => {
                let value = Value::varchar(string(object.cast()?)?);
                if unknown || (target.id() == Id::Varchar && target.alias().is_none()) {
                    return Ok(value);
                }
                cast_to(value, target)
            }
            Kind::Decimal => decimal::to_value(object),
            Kind::Uuid => uuid(object),
            Kind::Datetime => temporal::datetime(object, target),
            Kind::Time => temporal::time(object),
            Kind::Date => Ok(Value::date(temporal::date(object)?)),
            Kind::Timedelta => temporal::interval(object),
            Kind::Bytes | Kind::ByteArray | Kind::MemoryView => blob(&bytes_of(object, kind)?, target),
            Kind::List => self.list(object, target),
            Kind::Tuple => match target.id() {
                Id::Struct | Id::Tuple => self.tuple_to_struct(object.cast()?, target),
                Id::Unknown | Id::List | Id::Array => self.list(object, target),
                _ => Err(tuple_mismatch(target)),
            },
            Kind::Dict => self.dict(object.cast()?, target),
            Kind::NdArray | Kind::NdDatetime => {
                self.convert(&object.call_method0(intern!(py, "tolist"))?, target)
            }
            Kind::Value => {
                let inner = object.getattr(intern!(py, "object"))?;
                self.value(&inner, &declared_type(object)?)
            }
            Kind::Other => Err(unsupported(object)),
        }
    }

    fn integer(object: &Bound<'_, PyAny>, target: &LogicalType) -> Result<Value> {
        let value = match Integer::read(object)? {
            Some(Integer::Signed(value)) => Integer::Signed(value),
            wide => {
                refuse_wide(wide, target)?;
                wide.ok_or_else(|| too_large(object))?
            }
        }
        .to_value();
        if target.id() == Id::Unknown {
            return Ok(value);
        }
        cast_to(value, target)
    }

    fn list(&self, object: &Bound<'_, PyAny>, target: &LogicalType) -> Result<Value> {
        let wanted = match target.id() {
            Id::List | Id::Array => target.child_type(),
            _ => None,
        };
        let mut values = Vec::with_capacity(object.len()?);
        let mut element = LogicalType::SQLNULL;
        for index in 0..values.capacity() {
            let value = self.value(&item(object, index)?, wanted.unwrap_or(&LogicalType::UNKNOWN))?;
            element = max_type(&element, value.logical_type());
            values.push(value);
        }
        let values = list_of(values, &element)?;
        Ok(if target.id() == Id::Array {
            Value::array(element, values)
        } else {
            Value::list(element, values)
        })
    }

    fn tuple_to_struct(&self, tuple: &Bound<'_, PyTuple>, target: &LogicalType) -> Result<Value> {
        let fields = target.struct_children().unwrap_or_default();
        check_struct_size(tuple.len(), fields.len())?;
        let mut children = Vec::with_capacity(fields.len());
        for (index, (name, kind)) in fields.iter().enumerate() {
            children.push((name.clone(), self.value(&tuple.get_item(index)?, kind)?));
        }
        Ok(Value::struct_value(children))
    }

    /// Converts the object into the row of a flat vector.
    pub fn write(&self, object: &Bound<'_, PyAny>, vector: &mut Vector, row: usize) -> Result<()> {
        let id = vector.logical_type().id();
        let kind = Kind::of(object)?;
        match (kind, id) {
            (Kind::None, _) => vector.set_null(row),
            (Kind::Bool, Id::Boolean) => vector.values_mut::<bool>()[row] = object.extract()?,
            (Kind::Bool, _) => {
                let wanted = vector.logical_type().to_bytes();
                return Err(Error::new_bytes(
                    ErrorKind::MismatchType,
                    byte_format!(
                        "Type BOOLEAN does not match with {}. Python Conversion Failure: Expected a value of type {}, but got a value of type boolean",
                        wanted,
                        wanted
                    ),
                )
                .into());
            }
            (Kind::Float, Id::Double | Id::Float) => {
                let value = object.extract::<f64>()?;
                if self.nan_as_null && value.is_nan() {
                    vector.set_null(row);
                } else if id == Id::Double {
                    vector.values_mut::<f64>()[row] = value;
                } else {
                    vector.values_mut::<f32>()[row] = value as f32;
                }
            }
            (Kind::Float, _) => {
                let value = object.extract::<f64>()?;
                if self.nan_as_null && value.is_nan() {
                    vector.set_null(row);
                } else {
                    set(vector, row, cast_to(Value::double(value), vector.logical_type())?)?;
                }
            }
            (Kind::Integer, _) => return Self::write_integer(object, vector, row),
            (Kind::String, Id::Varchar) => {
                let text = object.cast::<PyString>()?;
                let added = match text.to_str() {
                    Ok(text) => vector.add_string(text.as_bytes()),
                    Err(_) => vector.add_string(string(text)?.as_bytes()),
                };
                vector.values_mut::<StringT>()[row] = added;
            }
            (Kind::Date | Kind::Datetime, Id::Date) => {
                vector.values_mut::<Date>()[row] = temporal::date(object)?;
            }
            (Kind::Time | Kind::Datetime, Id::Time) => {
                vector.values_mut::<Time>()[row] = temporal::time_of_day(object)?;
            }
            (Kind::Datetime, Id::Timestamp) => {
                vector.values_mut::<Timestamp>()[row] = temporal::local_timestamp(object)?;
            }
            (Kind::Bytes | Kind::ByteArray | Kind::MemoryView, _) => {
                set(vector, row, Value::blob(&bytes_of(object, kind)?))?;
            }
            (Kind::List | Kind::Tuple, Id::List | Id::Array) => return self.write_list(object, vector, row),
            (Kind::Tuple, Id::Struct | Id::Tuple) => {
                let tuple = object.cast::<PyTuple>()?;
                let children = vector.struct_children_mut().unwrap_or_default();
                check_struct_size(tuple.len(), children.len())?;
                for (index, child) in children.iter_mut().enumerate() {
                    self.write(&tuple.get_item(index)?, child, row)?;
                }
            }
            (Kind::NdArray | Kind::NdDatetime, _) => {
                let plain = object.call_method0(intern!(object.py(), "tolist"))?;
                return self.write(&plain, vector, row);
            }
            _ => {
                let value = self.convert(object, vector.logical_type())?;
                set(vector, row, value)?;
            }
        }
        Ok(())
    }

    fn write_integer(object: &Bound<'_, PyAny>, vector: &mut Vector, row: usize) -> Result<()> {
        let read = Integer::read(object)?;
        let Some(Integer::Signed(value)) = read else {
            refuse_wide(read, vector.logical_type())?;
            let wide = read.ok_or_else(|| too_large(object))?;
            return set(vector, row, cast_to(wide.to_value(), vector.logical_type())?);
        };
        macro_rules! narrow {
            ($native:ty, $name:literal) => {
                vector.values_mut::<$native>()[row] = <$native>::try_from(value).map_err(|_| {
                    invalid_input(concat!(
                        "Python Conversion Failure: Value out of range for type ",
                        $name
                    ))
                })?
            };
        }
        match vector.logical_type().id() {
            Id::BigInt => vector.values_mut::<i64>()[row] = value,
            Id::Integer => narrow!(i32, "INT"),
            Id::SmallInt => narrow!(i16, "SMALLINT"),
            Id::TinyInt => narrow!(i8, "TINYINT"),
            Id::UBigInt => narrow!(u64, "UBIGINT"),
            Id::UInteger => narrow!(u32, "UINTEGER"),
            Id::USmallInt => narrow!(u16, "USMALLINT"),
            Id::UTinyInt => narrow!(u8, "UTINYINT"),
            Id::HugeInt => vector.values_mut::<i128>()[row] = value.into(),
            Id::UHugeInt => narrow!(u128, "UHUGEINT"),
            Id::Double => vector.values_mut::<f64>()[row] = value as f64,
            Id::Float => vector.values_mut::<f32>()[row] = value as f32,
            _ => set(vector, row, cast_to(Value::bigint(value), vector.logical_type())?)?,
        }
        Ok(())
    }

    fn write_list(&self, object: &Bound<'_, PyAny>, vector: &mut Vector, row: usize) -> Result<()> {
        let length = object.len()?;
        let malformed = || Error::internal("A list vector lacks its elements");
        if let Some((_, size)) = vector.logical_type().array_child() {
            let size = size as usize;
            if length != size {
                return Err(invalid_input(format!(
                    "Python Conversion Failure: Array size mismatch - expected an array of size {size}, but got a list of size {length}"
                )));
            }
            let child = vector.array_child_mut().ok_or_else(malformed)?;
            for index in 0..length {
                self.write(&item(object, index)?, child, row * size + index)?;
            }
            return Ok(());
        }
        let start = vector.list_child().ok_or_else(malformed)?.1;
        let child = vector.list_child_mut().ok_or_else(malformed)?;
        if start + length > child.capacity() {
            child.resize((start + length).max(2 * child.capacity()));
        }
        for index in 0..length {
            self.write(&item(object, index)?, child, start + index)?;
        }
        vector.set_list_size(start + length);
        vector.values_mut::<ListEntry>()[row] = ListEntry::new(start, length);
        Ok(())
    }
}

/// The nanoseconds since the epoch of a pandas `Timestamp` that has some, which no `datetime`
/// holds; `zoned` for one with a time zone.
pub fn timestamp_nanoseconds(object: &Bound<'_, PyAny>, zoned: bool) -> Result<Option<i64>> {
    let py = object.py();
    let datetime = python::DATETIME.get(py)?;
    if object.get_type().is(&datetime) || !object.is_instance(&datetime)? {
        return Ok(None);
    }
    // One without nanoseconds reads as the datetime it is: its value in nanoseconds overflows
    // outside the years 1677 to 2262. The nanosecond of NaT is NaN.
    let nanosecond = object
        .getattr(intern!(py, "nanosecond"))
        .ok()
        .filter(pyo3::types::PyAnyMethods::is_instance_of::<PyInt>);
    let Some(nanosecond) = nanosecond else {
        return Ok(None);
    };
    if nanosecond.extract::<i64>()? <= 0 || object.getattr(intern!(py, "tzinfo"))?.is_none() == zoned {
        return Ok(None);
    }
    Ok(Some(object.getattr(intern!(py, "value"))?.extract()?))
}

/// Refuses an int beyond 64 bits for a type that never holds one.
fn refuse_wide(value: Option<Integer>, target: &LogicalType) -> Result<()> {
    let refused = match target.id() {
        Id::BigInt
        | Id::Integer
        | Id::SmallInt
        | Id::TinyInt
        | Id::UInteger
        | Id::USmallInt
        | Id::UTinyInt => true,
        Id::UBigInt => matches!(value, None | Some(Integer::Huge(1..) | Integer::UnsignedHuge(_))),
        _ => false,
    };
    if refused {
        return Err(Error::invalid_input(byte_format!(
            "Python Conversion Failure: Value out of range for type {}",
            target.to_bytes()
        ))
        .into());
    }
    Ok(())
}

fn uuid(object: &Bound<'_, PyAny>) -> Result<Value> {
    let text = object.str()?;
    let text = text.to_str()?;
    Uuid::parse(text.as_bytes(), false)
        .map(Value::uuid)
        .ok_or_else(|| Error::conversion(format!("Could not convert string '{text}' to INT128")).into())
}

fn item<'py>(object: &Bound<'py, PyAny>, index: usize) -> PyResult<Bound<'py, PyAny>> {
    match object.cast::<PyList>() {
        Ok(list) => list.get_item(index),
        Err(_) => object.get_item(index),
    }
}

fn check_struct_size(elements: usize, children: usize) -> Result<()> {
    if elements == children {
        return Ok(());
    }
    Err(invalid_input(format!(
        "Tried to create a STRUCT value from a tuple containing {elements} elements, but the STRUCT consists of {children} children"
    )))
}

fn tuple_mismatch(target: &LogicalType) -> Failure {
    Error::invalid_input(byte_format!(
        "Can't convert tuple to a Value of type {}",
        target.to_bytes()
    ))
    .into()
}

/// Stores a value, cast to the type of the vector when it is of another.
fn set(vector: &mut Vector, row: usize, value: Value) -> Result<()> {
    if value.is_null() {
        vector.set_null(row);
        return Ok(());
    }
    let value = if value.logical_type() == vector.logical_type() {
        value
    } else {
        value.default_cast_as(vector.logical_type())?
    };
    Ok(vector.set_value(row, &value)?)
}
