//! The bodies of the methods of a connection, by the name of the method.

pub use super::execute::{
    begin, checkpoint, commit, execute, executemany, extract_statements, get_table_names, prepare_script,
    rollback,
};
pub use super::extensions::{
    disable_profiling, enable_profiling, get_profiling_information, install_extension, load_extension,
};
pub use super::fetch::{
    abort, complete, description, fetch_df_chunk, fetchall, fetchdf, fetchmany, fetchnumpy, fetchone,
    result_as_arrow, rowcount, tf, torch,
};
pub use super::register::{append, register, register_arrow_source, register_declared, unregister};
pub use super::udf::{create_function, remove_function};
pub use crate::appender::{appender, query_appender};
pub use crate::files::{
    filesystem_is_registered, list_filesystems, register_filesystem, unregister_filesystem,
};

use super::PyConnection;
use crate::error::Result;
use crate::function::{Arguments, Nothing};
use crate::sqltype::{self, PySqlType, constructors};
use pyo3::prelude::*;
use pyo3::types::PyWeakrefReference;

type Connection<'py> = Bound<'py, PyConnection>;

pub fn exit<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<Nothing> {
    connection.get().close(call.py)?;
    match call.some(0) {
        None => Ok(Nothing),
        // The block's own exception goes on.
        Some(_) => Err(PyErr::from_value(call.object(1)).into()),
    }
}

pub fn close<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<Nothing> {
    connection.get().close(call.py)?;
    Ok(Nothing)
}

pub fn cursor<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<Connection<'py>> {
    let py = call.py;
    let this = connection.get();
    let database = this.database()?;
    let cursor = Bound::new(py, PyConnection::connect_to(py, database)?)?;
    let weak = PyWeakrefReference::new(&cursor)?.unbind();
    let mut cursors = super::lock(&this.cursors);
    cursors.retain(|cursor| cursor.bind(py).upgrade().is_some());
    cursors.push(weak);
    drop(cursors);
    Ok(cursor)
}

pub fn interrupt<'py>(connection: &Connection<'py>, _: &Arguments<'_, 'py>) -> Result<Nothing> {
    connection.get().session_while_busy()?.client().interrupt();
    Ok(Nothing)
}

pub fn query_progress<'py>(connection: &Connection<'py>, _: &Arguments<'_, 'py>) -> Result<f64> {
    let session = connection.get().session_while_busy()?;
    Ok(session.client().query_progress().percentage)
}

pub fn sqltype<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<PySqlType> {
    let name = call.text(0)?;
    let session = connection.get().session()?;
    Ok(PySqlType(sqltype::parse(call.py, &name, Some(&session))?))
}

macro_rules! constructors {
    ($($name:ident = $constructor:ident;)*) => {$(
        pub fn $name<'py>(_: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<PySqlType> {
            constructors::$constructor(call)
        }
    )*};
}

constructors! {
    array_type = array;
    list_type = list;
    map_type = map;
    struct_type = structure;
    union_type = union;
    enum_type = enumeration;
    decimal_type = decimal;
    string_type = string;
}
