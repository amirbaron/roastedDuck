//! The parameters of `postgres_query`, encoded by their DuckDB type
//! (`postgres_parameters.cpp`).
use crate::Parameter;
use roastedduck_common::{Error, Result};
use roastedduck_types::{LogicalTypeId as L, Value};

/// Encodes a value for a parameter that the server described as type `oid`.
pub fn encode(oid: u32, value: &Value) -> Result<Parameter> {
    if value.is_null() {
        return Ok(Parameter {
            oid,
            bytes: None,
            text: false,
        });
    }
    let bytes = match value.logical_type().id() {
        L::Varchar => {
            let bytes = value
                .as_bytes()
                .ok_or_else(|| Error::internal("Invalid string parameter"))?;
            // libpq's text parameters are C strings; lengths are ignored.
            let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
            return Ok(Parameter {
                oid,
                bytes: Some(bytes[..end].to_vec()),
                text: true,
            });
        }
        L::TinyInt | L::UTinyInt | L::SmallInt => (value
            .as_i128()
            .ok_or_else(|| Error::internal("Invalid integer parameter"))?
            as i16)
            .to_be_bytes()
            .to_vec(),
        L::USmallInt | L::Integer => (value
            .as_i128()
            .ok_or_else(|| Error::internal("Invalid integer parameter"))?
            as i32)
            .to_be_bytes()
            .to_vec(),
        L::UInteger | L::BigInt => (value
            .as_i128()
            .ok_or_else(|| Error::internal("Invalid integer parameter"))?
            as i64)
            .to_be_bytes()
            .to_vec(),
        L::Float => value
            .as_f32()
            .ok_or_else(|| Error::internal("Invalid float parameter"))?
            .to_be_bytes()
            .to_vec(),
        L::Double => value
            .as_f64()
            .ok_or_else(|| Error::internal("Invalid double parameter"))?
            .to_be_bytes()
            .to_vec(),
        _ => {
            return Err(Error::binder(format!(
                "Unsupported parameter type: {}",
                value.logical_type()
            )));
        }
    };
    Ok(Parameter {
        oid,
        bytes: Some(bytes),
        text: false,
    })
}
