//! `DuckDBPyType`: a SQL type as a Python object, and the Python objects that stand for one.

use crate::class;
use crate::connection::{self, PyConnection};
use crate::engine::connection::Session;
use crate::error::{Failure, Result, invalid_input};
use crate::function::{self, Arguments, Target, native_functions};
use crate::python::{self, text};
use pyo3::IntoPyObjectExt;
use pyo3::exceptions::{PyAttributeError, PyException, PyTypeError};
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyBool, PyByteArray, PyBytes, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple, PyType};
use roastedduck_common::{ByteString, Error};
use roastedduck_types::{LogicalType, LogicalTypeId, StringTypeInfo, TypeInfo};
use std::sync::Arc;

#[pyclass(module = "_duckdb._sqltypes", name = "DuckDBPyType", frozen, weakref)]
#[derive(Clone, Debug)]
pub struct PySqlType(pub LogicalType);

/// The type a Python object stands for: a `DuckDBPyType`, the text of one, a class, `list[...]`
/// and `dict[..., ...]`, a union of them, or a dict for a STRUCT. Texts are read on `session`,
/// or on the default connection.
pub fn resolve(object: &Bound<'_, PyAny>, session: Option<&Arc<Session>>) -> Result<LogicalType> {
    let py = object.py();
    if let Ok(class) = object.cast::<PyType>() {
        return from_class(class);
    }
    if let Ok(name) = object.cast::<PyString>() {
        return parse(py, &python::string(name)?, session);
    }
    if python::GENERIC_ALIAS.has_instance(object)? {
        return from_generic_alias(object, session);
    }
    if let Ok(fields) = object.cast::<PyDict>() {
        return from_dict(fields, session);
    }
    if is_union(object)? {
        return from_union(object, session);
    }
    if let Ok(known) = object.cast::<PySqlType>() {
        return Ok(known.get().0.clone());
    }
    Err(Error::not_implemented(format!(
        "Could not convert from object of type '{}' to DuckDBPyType",
        object.get_type().str()?.to_str()?
    ))
    .into())
}

pub fn parse(py: Python<'_>, name: &str, session: Option<&Arc<Session>>) -> Result<LogicalType> {
    match session {
        Some(session) => Ok(session.parse_type_name(name)?),
        None => Ok(connection::default(py)?.get().session()?.parse_type_name(name)?),
    }
}

/// The type an object stands for, or None when it is no type. Only an `Exception` says so: an
/// interrupt raised meanwhile belongs to the caller.
pub fn try_resolve(object: &Bound<'_, PyAny>) -> Result<Option<LogicalType>> {
    match resolve(object, None) {
        Ok(found) => Ok(Some(found)),
        Err(Failure::Python(error)) if !error.is_instance_of::<PyException>(object.py()) => Err(error.into()),
        Err(_) => Ok(None),
    }
}

fn is_union(object: &Bound<'_, PyAny>) -> Result<bool> {
    let py = object.py();
    if python::UNION_TYPE.has_instance(object)? {
        return Ok(true);
    }
    let origin = python::GET_ORIGIN.get(py)?.call1((object,))?;
    Ok(origin.is(&python::TYPING_UNION.get(py)?))
}

fn from_class(class: &Bound<'_, PyType>) -> Result<LogicalType> {
    let py = class.py();
    if class.is(py.get_type::<PyString>()) {
        return Ok(LogicalType::VARCHAR);
    }
    if class.is(py.get_type::<PyInt>()) {
        return Ok(LogicalType::BIGINT);
    }
    if class.is(py.get_type::<PyByteArray>()) || class.is(py.get_type::<PyBytes>()) {
        return Ok(LogicalType::BLOB);
    }
    if class.is(py.get_type::<PyFloat>()) {
        return Ok(LogicalType::DOUBLE);
    }
    if class.is(py.get_type::<PyBool>()) {
        return Ok(LogicalType::BOOLEAN);
    }
    from_numpy_class(class)?.ok_or_else(|| {
        Failure::Python(PyTypeError::new_err(
            "Could not convert from unknown 'type' to DuckDBPyType",
        ))
    })
}

/// The type of a concrete numpy scalar class, read through `numpy.dtype` so that converting a
/// class never calls it. Reading one costs more than the rest of converting a value of it, so
/// numpy's own classes are read once; keeping a class made at run time would keep it alive.
fn from_numpy_class(class: &Bound<'_, PyType>) -> Result<Option<LogicalType>> {
    static KNOWN: PyOnceLock<Py<PyDict>> = PyOnceLock::new();
    let py = class.py();
    let Some(generic) = python::NUMPY_GENERIC.find_loaded(py)? else {
        return Ok(None);
    };
    if !class.is_subclass(&generic)? {
        return Ok(None);
    }
    let known = KNOWN.get_or_init(py, || PyDict::new(py).unbind()).bind(py);
    if let Some(name) = known.get_item(class)? {
        return Ok(numpy_type(name.extract()?));
    }
    if !derives_from_concrete_scalar(class)? {
        return Ok(None);
    }
    let dtype = match python::NUMPY.get(py)?.getattr("dtype")?.call1((class,)) {
        Ok(dtype) => dtype,
        // A scalar class numpy refuses a dtype for is no type either.
        Err(error) if error.is_instance_of::<PyException>(py) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    // numpy maps a class onto the dtype of the scalar type it derives from, and only such a
    // class is that type.
    let scalar = dtype.getattr("type")?;
    if !class.is_subclass(&scalar)? {
        return Ok(None);
    }
    // The name, because the C type behind a numpy type depends on the platform.
    let name = dtype.str()?;
    let found = numpy_type(name.to_str()?);
    if found.is_some() && class.is(&scalar) {
        known.set_item(class, name)?;
    }
    Ok(found)
}

/// Whether the numpy class a class is or derives from first is concrete: numpy 1.x gives an
/// abstract base a dtype with a `DeprecationWarning`.
fn derives_from_concrete_scalar(class: &Bound<'_, PyType>) -> Result<bool> {
    const ABSTRACT: [&str; 10] = [
        "generic",
        "number",
        "integer",
        "signedinteger",
        "unsignedinteger",
        "inexact",
        "floating",
        "complexfloating",
        "flexible",
        "character",
    ];
    for ancestor in class.mro().iter() {
        let module = ancestor.getattr_opt("__module__")?;
        if module.is_some_and(|module| module.eq("numpy").unwrap_or(false)) {
            let name = ancestor.getattr("__name__")?.extract::<String>()?;
            return Ok(!ABSTRACT.contains(&name.as_str()));
        }
    }
    Ok(false)
}

fn numpy_type(name: &str) -> Option<LogicalType> {
    Some(match name {
        "bool" => LogicalType::BOOLEAN,
        "int8" => LogicalType::TINYINT,
        "uint8" => LogicalType::UTINYINT,
        "int16" => LogicalType::SMALLINT,
        "uint16" => LogicalType::USMALLINT,
        "int32" => LogicalType::INTEGER,
        "uint32" => LogicalType::UINTEGER,
        "int64" => LogicalType::BIGINT,
        "uint64" => LogicalType::UBIGINT,
        "float16" | "float32" => LogicalType::FLOAT,
        "float64" => LogicalType::DOUBLE,
        _ => return None,
    })
}

fn from_generic_alias(object: &Bound<'_, PyAny>, session: Option<&Arc<Session>>) -> Result<LogicalType> {
    let py = object.py();
    let origin = object.getattr("__origin__")?;
    let arguments = object.getattr("__args__")?.cast_into::<PyTuple>()?;
    if origin.is(py.get_type::<PyList>()) {
        if arguments.len() != 1 {
            return Err(Error::not_implemented("Can only create a LIST from a single type").into());
        }
        return Ok(LogicalType::list(resolve(&arguments.get_item(0)?, session)?));
    }
    if origin.is(py.get_type::<PyDict>()) {
        if !is_map(&arguments)? {
            return Err(Error::not_implemented(
                "Can only create a MAP from a dict if args is formed correctly",
            )
            .into());
        }
        return Ok(LogicalType::map(
            resolve(&arguments.get_item(0)?, session)?,
            resolve(&arguments.get_item(1)?, session)?,
        ));
    }
    Err(invalid_input(format!(
        "Could not convert from '{}' to DuckDBPyType",
        origin.str()?.to_str()?
    )))
}

fn is_map(arguments: &Bound<'_, PyTuple>) -> Result<bool> {
    if arguments.len() != 2 {
        return Ok(false);
    }
    for argument in arguments.iter() {
        let stands_for_type = argument.is_instance_of::<PyType>()
            || argument.is_instance_of::<PyString>()
            || argument.is_instance_of::<PyDict>()
            || argument.is_instance_of::<PySqlType>()
            || python::GENERIC_ALIAS.has_instance(&argument)?
            || is_union(&argument)?;
        if !stands_for_type {
            return Ok(false);
        }
    }
    Ok(true)
}

fn from_union(object: &Bound<'_, PyAny>, session: Option<&Arc<Session>>) -> Result<LogicalType> {
    let none = object.py().None().into_bound(object.py()).get_type();
    // `Optional` adds NoneType, and every type of DuckDB is nullable.
    let mut members = Vec::new();
    for argument in object.getattr("__args__")?.cast_into::<PyTuple>()?.iter() {
        if !argument.is(&none) {
            members.push(resolve(&argument, session)?);
        }
    }
    if members.len() == 1 {
        return Ok(members.remove(0));
    }
    let named = members.into_iter().enumerate();
    Ok(LogicalType::union_type(
        named
            .map(|(index, member)| (format!("u{}", index + 1).into(), member))
            .collect(),
    ))
}

fn from_dict(fields: &Bound<'_, PyDict>, session: Option<&Arc<Session>>) -> Result<LogicalType> {
    if fields.is_empty() {
        return Err(invalid_input(
            "Could not convert empty dictionary to a duckdb STRUCT type",
        ));
    }
    let mut members = Vec::with_capacity(fields.len());
    for (name, kind) in fields.iter() {
        members.push((python::to_text(&name)?.into(), resolve(&kind, session)?));
    }
    Ok(LogicalType::struct_type(members))
}

/// The fields of `struct_type` and `union_type`: a list of types, or a dict of them by name.
fn child_list(container: &Bound<'_, PyAny>) -> Result<Vec<(ByteString, LogicalType)>> {
    let resolve = |kind: &Bound<'_, PyAny>| -> Result<LogicalType> {
        match try_resolve(kind)? {
            Some(found) => Ok(found),
            None => Err(invalid_input(format!(
                "object has to be a list of DuckDBPyType's, not '{}'",
                kind.get_type().str()?.to_str()?
            ))),
        }
    };
    if let Ok(fields) = container.cast::<PyList>() {
        return fields
            .iter()
            .enumerate()
            .map(|(index, kind)| Ok((format!("v{}", index + 1).into(), resolve(&kind)?)))
            .collect();
    }
    if let Ok(fields) = container.cast::<PyDict>() {
        return fields
            .iter()
            .map(|(name, kind)| Ok((python::to_text(&name)?.into(), resolve(&kind)?)))
            .collect();
    }
    Err(invalid_input(format!(
        "Can not construct a child list from object of type '{}', only dict/list is supported",
        container.get_type().str()?.to_str()?
    )))
}

/// The collation of a VARCHAR that has one.
pub fn collation(kind: &LogicalType) -> Option<&ByteString> {
    match kind.info() {
        Some(TypeInfo::String(info)) => Some(&info.collation).filter(|collation| !collation.is_empty()),
        _ => None,
    }
}

impl PySqlType {
    fn child(&self, name: &str) -> PyResult<Self> {
        let kind = &self.0;
        if let Some((key, value)) = kind.map_key_value() {
            if name.eq_ignore_ascii_case("key") {
                return Ok(Self(key.clone()));
            }
            if name.eq_ignore_ascii_case("value") {
                return Ok(Self(value.clone()));
            }
            return Err(PyAttributeError::new_err(format!(
                "Tried to get a child from a map by the name of '{name}', but this type only has 'key' and 'value' children"
            )));
        }
        let fields = kind.struct_children().or_else(|| kind.union_members());
        if let Some((_, child)) = fields.and_then(|fields| {
            fields
                .iter()
                .find(|(field, _)| field.as_bytes().eq_ignore_ascii_case(name.as_bytes()))
        }) {
            return Ok(Self(child.clone()));
        }
        if kind.id() == LogicalTypeId::List
            && name.eq_ignore_ascii_case("child")
            && let Some(child) = kind.child_type()
        {
            return Ok(Self(child.clone()));
        }
        Err(PyAttributeError::new_err(format!(
            "Tried to get child type by the name of '{name}', but this type either isn't nested, or it doesn't have a child by that name"
        )))
    }

    fn children<'py>(&self, py: Python<'py>) -> Result<Bound<'py, PyList>> {
        let kind = &self.0;
        let children = PyList::empty(py);
        let named = |name: &[u8], child: &LogicalType| -> Result<()> {
            Ok(children.append((text(py, name)?, Self(child.clone())))?)
        };
        match kind.id() {
            LogicalTypeId::List => {
                if let Some(child) = kind.child_type() {
                    named(b"child", child)?;
                }
            }
            LogicalTypeId::Array => {
                if let Some((child, size)) = kind.array_child() {
                    named(b"child", child)?;
                    children.append(("size", size))?;
                }
            }
            LogicalTypeId::Enum => {
                let values = PyList::empty(py);
                for value in kind.enum_values().unwrap_or_default() {
                    values.append(text(py, value)?)?;
                }
                children.append(("values", values))?;
            }
            LogicalTypeId::Struct | LogicalTypeId::Tuple | LogicalTypeId::Union => {
                let fields = kind.struct_children().or_else(|| kind.union_members());
                for (name, child) in fields.unwrap_or_default() {
                    named(name, child)?;
                }
            }
            LogicalTypeId::Map => {
                if let Some((key, value)) = kind.map_key_value() {
                    named(b"key", key)?;
                    named(b"value", value)?;
                }
            }
            LogicalTypeId::Decimal => {
                let (width, scale) = kind.decimal_properties().unwrap_or_default();
                children.append(("precision", width))?;
                children.append(("scale", scale))?;
            }
            _ => {
                return Err(invalid_input(
                    "This type is not nested so it doesn't have children",
                ));
            }
        }
        Ok(children)
    }
}

#[pymethods]
impl PySqlType {
    #[new]
    #[pyo3(signature = (*args, **kwargs))]
    #[classmethod]
    fn new(
        class: &Bound<'_, PyType>,
        args: &Bound<'_, PyTuple>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        let py = args.py();
        construct(args, kwargs)
            .unwrap_or_else(|| Err(construction_mismatch(class, args, kwargs)))
            .map(Self)
            .map_err(|failure| failure.into_python(py))
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
        let py = other.py();
        // A str is compared by its text and never parsed.
        if let Ok(other) = other.cast::<PyString>()
            && let Ok(other) = other.to_str()
        {
            return self
                .0
                .to_bytes()
                .eq_ignore_ascii_case(other.as_bytes())
                .into_py_any(py);
        }
        match try_resolve(other).map_err(|failure| failure.into_python(py))? {
            Some(other) => (self.0 == other).into_py_any(py),
            None => Ok(py.NotImplemented()),
        }
    }

    fn __reduce__(slf: &Bound<'_, Self>) -> PyResult<()> {
        Err(class::cannot_pickle(slf.as_any()))
    }
}

/// `DuckDBPyType(...)`: a text with an optional connection, or one object. None when the
/// arguments fit neither.
fn construct(args: &Bound<'_, PyTuple>, kwargs: Option<&Bound<'_, PyDict>>) -> Option<Result<LogicalType>> {
    let py = args.py();
    let named = |name: &str| kwargs.and_then(|kwargs| kwargs.get_item(name).ok().flatten());
    let given = kwargs.map_or(0, PyDictMethods::len);
    let first = args.get_item(0).ok().or_else(|| named("type_str"))?;
    let connection = args.get_item(1).ok().or_else(|| named("connection"));
    let used =
        args.len() + usize::from(named("type_str").is_some()) + usize::from(named("connection").is_some());
    if used != args.len() + given || used > 2 {
        return None;
    }
    if let Ok(name) = first.cast::<PyString>()
        && let Ok(name) = name.to_str()
    {
        let session = match connection.filter(|connection| !connection.is_none()) {
            None => None,
            Some(connection) => match connection.cast::<PyConnection>().ok()?.get().session() {
                Ok(session) => Some(session),
                Err(failure) => return Some(Err(failure)),
            },
        };
        return Some(parse(py, name, session.as_ref()));
    }
    (args.len() == 1 && given == 0 && !first.is_none()).then(|| resolve(&first, None))
}

fn construction_mismatch(
    class: &Bound<'_, PyType>,
    args: &Bound<'_, PyTuple>,
    kwargs: Option<&Bound<'_, PyDict>>,
) -> Failure {
    let result = "_duckdb._sqltypes.DuckDBPyType";
    let mut signatures = vec![format!(
        "(cls: object, type_str: str, connection: _duckdb.DuckDBPyConnection | None = None) -> {result}"
    )];
    signatures.resize(4, format!("(arg0: object, arg1: object, /) -> {result}"));
    let given = std::iter::once(class.as_any().clone()).chain(args.iter());
    let named = kwargs.into_iter().flatten();
    function::mismatch("__new__", &signatures, given, named)
}

native_functions! {
    __repr__ = c"__repr__" "(self) -> str" "Stringified representation of the type object" => |call| Ok(text(call.py, &call.this::<PySqlType>().0.to_bytes())?);
    __hash__ = c"__hash__" "(self) -> int" "" => |call| Ok(text(call.py, &call.this::<PySqlType>().0.to_bytes())?.hash()?);
    __getattr__ = c"__getattr__" "(self, name: str) -> _duckdb._sqltypes.DuckDBPyType" "Get the child type by 'name'" => |call| Ok(call.this::<PySqlType>().child(&call.text(0)?)?);
    // An operator leaves an operand of another type to that type.
    __getitem__ = c"__getitem__" "(self, arg: str, /) -> _duckdb._sqltypes.DuckDBPyType" "Get the child type by 'name'" => |call| match call.text(0) {
        Ok(name) => Ok(call.this::<PySqlType>().child(&name)?.into_py_any(call.py)?),
        Err(_) => Ok(call.py.NotImplemented()),
    };
    id = c"id" "(self) -> str" "" => |call| Ok(call.this::<PySqlType>().0.id().name().to_ascii_lowercase());
    children = c"children" "(self) -> list" "" => |call| call.this::<PySqlType>().children(call.py);
}

impl Arguments<'_, '_> {
    /// An argument that takes a type or what stands for one.
    pub fn sql_type(&self, index: usize) -> Result<LogicalType> {
        let value = self.some(index).ok_or_else(|| self.mismatch())?;
        try_resolve(value)?.ok_or_else(|| self.mismatch())
    }

    fn small_integer(&self, index: usize) -> Result<i32> {
        let value = self.given(index).ok_or_else(|| self.mismatch())?;
        value.extract::<i32>().map_err(|_| self.mismatch())
    }
}

/// The constructors of types, which the connection and the module both have.
pub mod constructors {
    use super::{
        Arguments, Error, LogicalType, LogicalTypeId, PySqlType, Result, StringTypeInfo, TypeInfo,
        child_list, invalid_input,
    };

    pub fn array(call: &Arguments<'_, '_>) -> Result<PySqlType> {
        let (element, size) = (call.sql_type(0)?, call.index(1)?);
        let size = u32::try_from(size).map_err(|_| {
            Error::internal(format!(
                "Information loss on integer cast: value {size} outside of target range [0, {}]",
                u32::MAX
            ))
        })?;
        Ok(PySqlType(LogicalType::array(element, size)))
    }

    pub fn list(call: &Arguments<'_, '_>) -> Result<PySqlType> {
        Ok(PySqlType(LogicalType::list(call.sql_type(0)?)))
    }

    pub fn map(call: &Arguments<'_, '_>) -> Result<PySqlType> {
        Ok(PySqlType(LogicalType::map(call.sql_type(0)?, call.sql_type(1)?)))
    }

    pub fn structure(call: &Arguments<'_, '_>) -> Result<PySqlType> {
        Ok(PySqlType(LogicalType::struct_type(child_list(&call.object(0))?)))
    }

    pub fn union(call: &Arguments<'_, '_>) -> Result<PySqlType> {
        let members = child_list(&call.object(0))?;
        if members.is_empty() {
            return Err(invalid_input("Can not create an empty union type!"));
        }
        Ok(PySqlType(LogicalType::union_type(members)))
    }

    pub fn enumeration(call: &Arguments<'_, '_>) -> Result<PySqlType> {
        call.text(0)?;
        call.sql_type(1)?;
        call.list(2)?;
        Err(Error::not_implemented("enum_type creation method is not implemented yet").into())
    }

    pub fn decimal(call: &Arguments<'_, '_>) -> Result<PySqlType> {
        let (width, scale) = (call.small_integer(0)?, call.small_integer(1)?);
        let width = width as u8;
        if width > LogicalType::MAX_DECIMAL_WIDTH {
            return Err(Error::internal(format!(
                "Decimal has a width of {width} which is bigger than the maximum supported width of {}",
                LogicalType::MAX_DECIMAL_WIDTH
            ))
            .into());
        }
        Ok(PySqlType(LogicalType::decimal(width, scale as u8)))
    }

    pub fn string(call: &Arguments<'_, '_>) -> Result<PySqlType> {
        let collation = call.text_or(0, "")?;
        Ok(PySqlType(if collation.is_empty() {
            LogicalType::VARCHAR
        } else {
            LogicalType::with_info(
                LogicalTypeId::Varchar,
                TypeInfo::String(StringTypeInfo {
                    collation: collation.into(),
                }),
            )
        }))
    }
}

pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    let types = PyModule::new(py, "_duckdb._sqltypes")?;
    types.setattr(
        "__doc__",
        "This module contains classes and methods related to typing",
    )?;
    let class = py.get_type::<PySqlType>();
    class.method::<__repr__>()?;
    class.method::<__hash__>()?;
    class.method::<__getattr__>()?;
    class.method::<__getitem__>()?;
    class.property::<id>()?;
    class.property::<children>()?;
    class::add(&types, &class)?;
    macro_rules! constants {
        ($($name:ident)*) => { $(types.setattr(stringify!($name), PySqlType(LogicalType::$name))?;)* };
    }
    constants! {
        SQLNULL BOOLEAN TINYINT UTINYINT SMALLINT USMALLINT INTEGER UINTEGER BIGINT UBIGINT HUGEINT UHUGEINT
        UUID FLOAT DOUBLE DATE TIMESTAMP TIMESTAMP_MS TIMESTAMP_NS TIMESTAMP_S TIME TIME_NS TIME_TZ TIMESTAMP_TZ
        VARCHAR BLOB BIT INTERVAL
    }
    types.setattr("VARIANT", PySqlType(LogicalType::variant()))?;
    class::add_submodule(module, &types)
}
