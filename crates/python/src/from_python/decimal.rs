//! `decimal.Decimal` as a DECIMAL, or as a DOUBLE when no DECIMAL is wide enough.

use crate::error::{Result, invalid_input};
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::{PyInt, PyString};
use roastedduck_common::Error;
use roastedduck_function::cast::ValueCast;
use roastedduck_types::{LogicalType, Value};

const MAX_WIDTH: i64 = 38;

enum Exponent {
    /// So many digits behind the point.
    Scale(i64),
    /// So many zeros behind the digits.
    Power(i64),
    Nan,
    Infinity,
}

struct Decimal {
    negative: bool,
    digits: Vec<u8>,
    exponent: Exponent,
}

impl Decimal {
    fn read(object: &Bound<'_, PyAny>) -> Result<Self> {
        let py = object.py();
        let parts = object.call_method0(intern!(py, "as_tuple"))?;
        Ok(Self {
            exponent: Exponent::read(&parts.getattr(intern!(py, "exponent"))?)?,
            negative: parts.getattr(intern!(py, "sign"))?.extract::<i8>()? != 0,
            digits: parts.getattr(intern!(py, "digits"))?.extract()?,
        })
    }

    /// The width and scale of the DECIMAL that holds the value, if there is one.
    fn width_and_scale(&self) -> Option<(u8, u8)> {
        let digits = i64::try_from(self.digits.len())
            .ok()
            .filter(|count| *count <= MAX_WIDTH)?;
        let (width, scale) = match self.exponent {
            Exponent::Power(power) => (digits.checked_add(power)?, 0),
            // One digit more than the scale, for the zero before the point.
            Exponent::Scale(scale) if scale > digits => (scale.checked_add(1)?, scale),
            Exponent::Scale(scale) => (digits, scale),
            Exponent::Nan | Exponent::Infinity => return None,
        };
        (width <= MAX_WIDTH).then_some((width as u8, scale as u8))
    }
}

impl Exponent {
    fn read(exponent: &Bound<'_, PyAny>) -> Result<Self> {
        if exponent.is_instance_of::<PyInt>() {
            let value = exponent.extract::<i64>()?;
            return Ok(if value >= 0 {
                Self::Power(value)
            } else {
                Self::Scale(value.saturating_neg())
            });
        }
        match exponent
            .cast::<PyString>()
            .ok()
            .and_then(|text| text.to_str().ok())
        {
            Some("n") => Ok(Self::Nan),
            Some("F") => Ok(Self::Infinity),
            _ => Err(Error::not_implemented(
                "Failed to convert decimal.Decimal value, exponent type is unknown",
            )
            .into()),
        }
    }
}

/// The type `to_value` gives.
pub fn type_of(object: &Bound<'_, PyAny>) -> Result<LogicalType> {
    let decimal = Decimal::read(object)?;
    Ok(match decimal.exponent {
        Exponent::Nan | Exponent::Infinity => LogicalType::FLOAT,
        _ => decimal
            .width_and_scale()
            .map_or(LogicalType::DOUBLE, |(width, scale)| {
                LogicalType::decimal(width, scale)
            }),
    })
}

pub fn to_value(object: &Bound<'_, PyAny>) -> Result<Value> {
    let decimal = Decimal::read(object)?;
    match decimal.exponent {
        Exponent::Nan => return Ok(Value::float(f32::NAN)),
        Exponent::Infinity if decimal.negative => return Ok(Value::float(f32::NEG_INFINITY)),
        Exponent::Infinity => return Ok(Value::float(f32::INFINITY)),
        _ => {}
    }
    let Some((width, scale)) = decimal.width_and_scale() else {
        let text = object.str()?;
        return Value::varchar(text.to_str()?)
            .try_cast(&LogicalType::DOUBLE)
            .map_err(|_| invalid_input(format!("Failed to convert Decimal value to DOUBLE: {text}")));
    };
    let mut unscaled = decimal
        .digits
        .iter()
        .fold(0_i128, |value, digit| value * 10 + i128::from(*digit));
    if let Exponent::Power(power) = decimal.exponent {
        unscaled *= 10_i128.pow(power as u32);
    }
    if decimal.negative {
        unscaled = -unscaled;
    }
    Ok(Value::decimal(unscaled, width, scale))
}
