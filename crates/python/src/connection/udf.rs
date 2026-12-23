//! Creating and removing functions written in Python.

use super::{PyConnection, lock};
use crate::enums::{self, Choice};
use crate::error::{Result, invalid_input};
use crate::function::Arguments;
use crate::python_udf::{self, Declaration};
use pyo3::prelude::*;
use roastedduck_common::Error;

type Connection<'py> = Bound<'py, PyConnection>;

/// Whether an enumeration argument chooses the second of its two members, given the names the
/// members go by.
fn is_second(call: &Arguments<'_, '_>, index: usize, class: &str, names: [&[&str]; 2]) -> Result<bool> {
    let Some(value) = call.given(index) else {
        return Ok(false);
    };
    match enums::read(value, class)? {
        Some(Choice::Number(0)) => Ok(false),
        Some(Choice::Number(1)) => Ok(true),
        Some(Choice::Name(name)) => names
            .iter()
            .position(|names| names.contains(&name.to_lowercase().as_str()))
            .map(|position| position == 1)
            .ok_or_else(|| call.mismatch()),
        _ => Err(call.mismatch()),
    }
}

pub fn create_function<'py>(
    connection: &Connection<'py>,
    call: &Arguments<'_, 'py>,
) -> Result<Connection<'py>> {
    let py = call.py;
    let this = connection.get();
    let function = call.object(1);
    if !function.is_callable() {
        return Err(call.mismatch());
    }
    let declaration = Declaration {
        name: call.text(0)?,
        parameters: call.some(2).cloned(),
        return_type: call.some(3).cloned(),
        arrow: is_second(call, 4, "PythonUDFType", [&["", "default", "native"], &["arrow"]])?,
        special_nulls: is_second(call, 5, "FunctionNullHandling", [&["", "default"], &["special"]])?,
        return_null: is_second(
            call,
            6,
            "PythonExceptionHandling",
            [&["", "default"], &["return_null"]],
        )?,
        side_effects: call.flag(7, false)?,
        function,
    };
    let session = {
        // Not held across the user code that converting the function runs.
        let _call = this.begin_call(py)?;
        let session = this.session()?;
        // Refused before any of that code runs.
        session.check_no_open_result()?;
        session
    };
    // Before the claim: a type name is parsed on this connection, which refuses while claimed.
    let set = python_udf::build(&declaration, &session)?;
    let _call = this.begin_call(py)?;
    let session = this.session()?;
    let name = &declaration.name;
    let is_known = lock(&this.functions).contains_key(&name.to_lowercase());
    py.detach(|| {
        session.with(|connection| {
            // Again, because converting ran user code that can open a result.
            connection.verify_no_open_result()?;
            connection.cancel_registration_transaction()?;
            if is_known {
                return Err(Error::not_implemented(format!(
                    "A function by the name of '{name}' is already created, creating multiple functions with the same name is not supported yet, please remove it first"
                )));
            }
            connection.register_scalar_function_set(set)
        })
    })?;
    let replaced = lock(&this.functions).insert(name.to_lowercase(), declaration.function.unbind());
    drop(replaced);
    Ok(connection.clone())
}

pub fn remove_function<'py>(
    connection: &Connection<'py>,
    call: &Arguments<'_, 'py>,
) -> Result<Connection<'py>> {
    let name = call.text(0)?;
    let this = connection.get();
    if !lock(&this.functions).contains_key(&name.to_lowercase()) {
        return Err(invalid_input(format!(
            "No function by the name of '{name}' was found in the list of registered functions"
        )));
    }
    let _call = this.begin_call(call.py)?;
    let session = this.session()?;
    call.py.detach(|| {
        session.with(|connection| {
            connection.verify_no_open_result()?;
            connection.remove_scalar_function(&name)
        })
    })?;
    let removed = lock(&this.functions).remove(&name.to_lowercase());
    drop(removed);
    Ok(connection.clone())
}
