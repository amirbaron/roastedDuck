//! Values as SQL literals.

use crate::variant::{VariantAccess, VariantData};
use crate::{LogicalTypeId, Value};
use roastedduck_common::{ByteString, Result, byte_format as format};

impl Value {
    /// The legacy infallible SQL formatter. Native callers that must propagate
    /// DuckDB's rendering exceptions use `try_to_sql_string`.
    pub fn to_sql_string(&self) -> ByteString {
        self.try_to_sql_string().unwrap_or_default()
    }

    /// DuckDB's `Value::ToSQLString`, including exceptions from VARCHAR conversion.
    pub fn try_to_sql_string(&self) -> Result<ByteString> {
        let ty = self.logical_type();
        if self.is_null() {
            return Ok(match ty.id() {
                LogicalTypeId::SqlNull => "NULL".into(),
                _ => format!("NULL::{ty}"),
            });
        }
        let text = || self.to_varchar_bytes();
        Ok(match ty.id() {
            LogicalTypeId::Uuid
            | LogicalTypeId::Date
            | LogicalTypeId::Time
            | LogicalTypeId::TimeNs
            | LogicalTypeId::Timestamp
            | LogicalTypeId::TimeTz
            | LogicalTypeId::TimestampTz
            | LogicalTypeId::TimestampTzNs
            | LogicalTypeId::TimestampSec
            | LogicalTypeId::TimestampMs
            | LogicalTypeId::TimestampNs
            | LogicalTypeId::Interval
            | LogicalTypeId::Blob
            | LogicalTypeId::Bit
            | LogicalTypeId::Geometry => format!("'{}'::{ty}", text()?),
            LogicalTypeId::Varchar | LogicalTypeId::Enum => {
                let text = text()?;
                if text == "\0" {
                    return Ok("chr(0)".into());
                }
                format!("'{}'", text.replace_byte(b'\'', b"''"))
            }
            LogicalTypeId::Struct | LogicalTypeId::Tuple => {
                let children = self.children().unwrap_or_default();
                let names = ty.struct_children().unwrap_or_default();
                let unnamed = ty.is_unnamed_struct();
                let fields = children
                    .iter()
                    .zip(names)
                    .map(|(child, (name, _))| {
                        let child = child.try_to_sql_string()?;
                        Ok(if unnamed {
                            child
                        } else {
                            format!("{}: {child}", crate::identifier::write_quoted_bytes(name, b'\''))
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                if unnamed {
                    // A single-element tuple needs a trailing comma to round-trip: `(1,)`;
                    // otherwise `(1)` is just grouping (`NestedToSQLString`).
                    let comma = if fields.len() == 1 { "," } else { "" };
                    format!("({}{comma})", ByteString::join(&fields, ", "))
                } else {
                    format!("{{{}}}", ByteString::join(&fields, ", "))
                }
            }
            LogicalTypeId::Float | LogicalTypeId::Double => {
                let float = self.as_f64().unwrap_or_default();
                if float.is_finite() && !(float == 0.0 && float.is_sign_negative()) {
                    text()?
                } else if ty.id() == LogicalTypeId::Double && !float.is_nan() {
                    ByteString::from(if float < 0.0 { "-1e1000" } else { "1e1000" })
                } else {
                    format!("'{}'::{ty}", text()?)
                }
            }
            LogicalTypeId::List | LogicalTypeId::Array => {
                let items = self
                    .children()
                    .unwrap_or_default()
                    .iter()
                    .map(Self::try_to_sql_string)
                    .collect::<Result<Vec<_>>>()?;
                format!("[{}]", ByteString::join(&items, ", "))
            }
            LogicalTypeId::Map => {
                let items = self
                    .children()
                    .unwrap_or_default()
                    .iter()
                    .map(|entry| {
                        let pair = entry.children().unwrap_or_default();
                        let render = |i: usize| {
                            pair.get(i)
                                .map_or_else(|| Ok(ByteString::new()), Self::try_to_sql_string)
                        };
                        Ok(format!("{}: {}", render(0)?, render(1)?))
                    })
                    .collect::<Result<Vec<_>>>()?;
                format!("MAP {{{}}}::{ty}", ByteString::join(&items, ", "))
            }
            LogicalTypeId::Union => {
                let (tag, member) = self
                    .union_tag_and_value()
                    .ok_or_else(|| roastedduck_common::Error::internal("union value without a valid tag"))?;
                let (name, _) = ty
                    .union_members()
                    .and_then(|members| members.get(usize::from(tag)))
                    .ok_or_else(|| roastedduck_common::Error::internal("union tag out of range"))?;
                let name = crate::identifier::sql_identifier_bytes(name);
                format!("union_value({name} := {})::{ty}", member.try_to_sql_string()?)
            }
            LogicalTypeId::Variant => {
                let data = VariantData::from_value(self)?
                    .ok_or_else(|| roastedduck_common::Error::internal("VARIANT value without data"))?;
                data.to_sql_value(0)?.variant_payload_sql()?
            }
            _ => text()?,
        })
    }

    /// Reconstruct each VARIANT member before the containing list or
    /// struct. Inferring a common element type would lose numeric widths.
    fn variant_payload_sql(&self) -> Result<ByteString> {
        if self.is_null() {
            return Ok("NULL::VARIANT".into());
        }
        let ty = self.logical_type();
        match ty.id() {
            LogicalTypeId::Variant => self.try_to_sql_string(),
            LogicalTypeId::Struct | LogicalTypeId::List => {
                let names = ty.struct_children().unwrap_or_default();
                let mut fields = Vec::new();
                for (index, child) in self.children().unwrap_or_default().iter().enumerate() {
                    let sql = child.variant_payload_sql()?;
                    if let Some((name, _)) = names.get(index) {
                        std::str::from_utf8(name).map_err(|_| {
                            roastedduck_common::utf8::invalid_unicode_error(name, "value construction")
                        })?;
                        let name = crate::identifier::write_quoted_bytes(name, b'\'');
                        fields.push(format!("{name}: {sql}"));
                    } else {
                        fields.push(sql);
                    }
                }
                let body = ByteString::join(&fields, ", ");
                Ok(if ty.id() == LogicalTypeId::Struct {
                    format!("CAST({{{body}}} AS VARIANT)")
                } else {
                    format!("CAST([{body}] AS VARIANT)")
                })
            }
            _ => Ok(format!(
                "CAST(CAST({} AS {ty}) AS VARIANT)",
                self.try_to_sql_string()?
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{LogicalType, Value};

    #[test]
    fn a_literal_has_the_type_of_its_value() {
        let list = Value::list(
            LogicalType::BIGINT,
            vec![Value::bigint(1), Value::null(LogicalType::BIGINT)],
        );
        for (value, sql) in [
            (Value::null(LogicalType::SQLNULL), "NULL"),
            (Value::null(LogicalType::DATE), "NULL::DATE"),
            (list, "[1, NULL::BIGINT]"),
            (Value::varchar("it's"), "'it''s'"),
        ] {
            assert_eq!(value.to_sql_string(), sql);
        }
    }
}
