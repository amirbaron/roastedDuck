//! Types, constants and casts.
use roastedduck_ast::ParsedExpression;
use roastedduck_types::{LogicalType, LogicalTypeId as L, Value};
use std::fmt::Write;

use super::{Failure, Writer, Written, unsupported};
use crate::postgres::literal;

pub(super) fn is_integer(ty: &LogicalType) -> bool {
    ty.is_integral()
}

/// A number without a floating point.
pub(super) fn is_exact(ty: &LogicalType) -> bool {
    ty.is_integral() || ty.id() == L::Decimal
}

pub(super) fn is_float(ty: &LogicalType) -> bool {
    matches!(ty.id(), L::Float | L::Double)
}

pub(super) fn is_number(ty: &LogicalType) -> bool {
    is_exact(ty) || is_float(ty)
}

pub(super) fn is_null(ty: &LogicalType) -> bool {
    ty.id() == L::SqlNull
}

pub(super) fn is_string(ty: &LogicalType) -> bool {
    ty.id() == L::Varchar || is_null(ty)
}

pub(super) fn is_date_or_time(ty: &LogicalType) -> bool {
    matches!(ty.id(), L::Date | L::Time | L::Timestamp | L::TimestampTz)
}

/// A date, or a date with a time.
pub(super) fn is_timestamp(ty: &LogicalType) -> bool {
    matches!(ty.id(), L::Date | L::Timestamp | L::TimestampTz)
}

/// Whether the server writes a value of this type as DuckDB does. A `true` is `t` there, unless
/// it is cast. Floating point numbers, intervals and blobs differ.
pub(super) fn has_same_text(ty: &LogicalType, is_cast: bool) -> bool {
    match ty.id() {
        L::Boolean => is_cast,
        L::SqlNull | L::Varchar | L::Decimal | L::Uuid | L::Enum => true,
        _ => is_integer(ty),
    }
}

/// The server's name of a type.
pub(super) fn type_name(ty: &LogicalType) -> Written {
    Ok(match ty.id() {
        L::Boolean => "BOOLEAN".into(),
        L::SmallInt => "SMALLINT".into(),
        L::Integer => "INTEGER".into(),
        L::BigInt => "BIGINT".into(),
        L::Float => "REAL".into(),
        L::Double => "DOUBLE PRECISION".into(),
        L::Decimal => {
            let (width, scale) = ty.decimal_properties().unwrap_or((18, 3));
            format!("NUMERIC({width},{scale})")
        }
        L::Varchar => "TEXT".into(),
        L::Date => "DATE".into(),
        L::Time => "TIME".into(),
        L::Timestamp => "TIMESTAMP".into(),
        L::TimestampTz => "TIMESTAMPTZ".into(),
        L::Interval => "INTERVAL".into(),
        L::Uuid => "UUID".into(),
        L::Blob => "BYTEA".into(),
        _ => return unsupported(format!("unsupported type {ty}")),
    })
}

pub(super) fn cast_sql(sql: &str, ty: &str) -> String {
    format!("CAST({sql} AS {ty})")
}

pub(super) fn double(sql: &str) -> String {
    cast_sql(sql, "DOUBLE PRECISION")
}

/// A literal that means the same whatever `standard_conforming_strings` is.
fn string(text: &str) -> String {
    if text.contains('\\') {
        format!("E{}", literal(&text.replace('\\', "\\\\")))
    } else {
        literal(text)
    }
}

/// The type of a result that the server would have as a `NUMERIC` without a scale, which is read
/// as a `DOUBLE`.
fn exact_type(ty: &LogicalType) -> Option<String> {
    match ty.id() {
        L::HugeInt => Some("NUMERIC(38,0)".into()),
        L::UHugeInt => Some("NUMERIC(39,0)".into()),
        L::Decimal => type_name(ty).ok(),
        L::List => exact_type(ty.child_type()?).map(|child| child + "[]"),
        _ => None,
    }
}

/// `sql` with the scale that its values have here.
pub(super) fn as_result(sql: String, ty: Option<&LogicalType>) -> String {
    match ty.and_then(exact_type) {
        Some(ty) => cast_sql(&sql, &ty),
        None => sql,
    }
}

impl<'q> Writer<'q> {
    pub(super) fn constant(&mut self, value: &Value) -> Written {
        let ty = value.logical_type();
        if value.is_null() {
            // The server takes a NULL without a type for text.
            return Ok(match type_name(ty) {
                Ok(name) => cast_sql("NULL", &name),
                Err(_) => "NULL".into(),
            });
        }
        let written = value.to_varchar()?;
        Ok(match ty.id() {
            L::Boolean => written.to_ascii_uppercase(),
            _ if is_integer(ty) => {
                if written.starts_with('-') {
                    format!("({written})")
                } else {
                    written
                }
            }
            // A literal with a point is a `NUMERIC` there. `inf` and `nan` need the type, too.
            L::Decimal | L::Float | L::Double => cast_sql(&literal(&written), &type_name(ty)?),
            // Without a type it gets that of what it is used with, as it does here.
            L::Varchar => string(value.as_str().unwrap_or(&written)),
            L::Blob => {
                let mut hex = String::new();
                for byte in value.as_bytes().unwrap_or_default() {
                    let _ = write!(hex, "{byte:02x}");
                }
                format!("decode('{hex}', 'hex')")
            }
            L::TimestampTz => {
                self.needs_time_zone = true;
                format!("TIMESTAMPTZ {}", literal(&written))
            }
            L::Date | L::Time | L::Timestamp | L::Interval | L::Uuid => {
                format!("{} {}", type_name(ty)?, literal(&written))
            }
            _ => return unsupported(format!("a constant of type {ty}")),
        })
    }

    pub(super) fn cast_expression(&mut self, child: &'q ParsedExpression, target: &LogicalType) -> Written {
        let Some(source) = self.infer(child)? else {
            return unsupported("cannot determine the source type of a cast");
        };
        let sql = self.expression(child)?;
        self.cast(sql, &source, target)
    }

    /// `sql`, which has the type `source`, cast as DuckDB casts it.
    pub(super) fn cast(&mut self, sql: String, source: &LogicalType, target: &LogicalType) -> Written {
        if source == target {
            return Ok(sql);
        }
        let plain = cast_sql(&sql, &type_name(target)?);
        if is_null(source) {
            return Ok(plain);
        }
        let from = source.id();
        let is_supported = match target.id() {
            L::SmallInt | L::Integer | L::BigInt => match from {
                // The server casts it to an INTEGER only.
                L::Boolean => return Ok(cast_sql(&cast_sql(&sql, "INTEGER"), &type_name(target)?)),
                // It rejects a text with a fraction or an exponent.
                L::Varchar => return Ok(cast_sql(&cast_sql(&sql, "NUMERIC"), &type_name(target)?)),
                _ => is_number(source),
            },
            L::Float | L::Double | L::Decimal => is_number(source) || from == L::Varchar,
            L::Boolean => {
                if is_integer(source) {
                    return Ok(format!("({sql} <> 0)"));
                }
                from == L::Varchar
            }
            L::Varchar => {
                if is_date_or_time(source) {
                    self.needs_iso_dates = true;
                    true
                } else {
                    has_same_text(source, true)
                }
            }
            L::Date | L::Timestamp | L::TimestampTz => is_timestamp(source) || from == L::Varchar,
            L::Time => matches!(from, L::Timestamp | L::TimestampTz | L::Varchar),
            L::Uuid => from == L::Varchar,
            _ => false,
        };
        if !is_supported {
            return unsupported(format!("unsupported cast from {source} to {target}"));
        }
        Ok(match target.id() {
            // A `NUMERIC` can be NaN. An infinite one is an error, as both are here.
            L::Decimal if is_float(source) => {
                let number = format!("CASE WHEN {sql} = 'NaN' THEN 'Infinity' ELSE {sql} END");
                cast_sql(&number, &type_name(target)?)
            }
            // The server says ` BC` behind the time.
            L::Varchar if is_timestamp(source) => format!(
                "(CASE WHEN {sql} < '0001-01-01' THEN regexp_replace({plain}, '^([^ ]+)(.*) BC$', {}) ELSE {plain} END)",
                string(r"\1 (BC)\2")
            ),
            // The time of an infinite date is NULL there, and an error here.
            L::Time if is_timestamp(source) => {
                format!("(CASE WHEN isfinite({sql}) THEN {plain} ELSE CAST(CAST({sql} AS TEXT) AS TIME) END)")
            }
            _ => plain,
        })
    }

    /// Fails unless the types of all `expressions` are known and pass `check`.
    pub(super) fn require(
        &mut self,
        name: &str,
        expressions: &[&'q ParsedExpression],
        check: impl Fn(&LogicalType) -> bool,
    ) -> Result<(), Failure> {
        for expression in expressions {
            if !self.infer(expression)?.as_ref().is_some_and(&check) {
                return unsupported(format!("unsupported argument type for {name}"));
            }
        }
        Ok(())
    }
}
