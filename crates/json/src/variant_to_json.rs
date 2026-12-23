//! VARIANT to JSON (DuckDB's `src/function/cast/variant/to_json.cpp`, the `JSONConverter`
//! visitor): objects and arrays nest, numbers stay numbers (wide integers, decimals and
//! bignums as raw numbers), and every other value is written as its text.

use roastedduck_common::Result;
use roastedduck_function::cast::{BoundCastInfo, CastParameters};
use roastedduck_types::variant::{VariantAccess, VariantLogicalType as V};
use roastedduck_types::variant_vector::VariantVectorView;
use roastedduck_types::{Value, Vector};

use crate::json_executors::{ColumnBuilder, StrBuilder};
use crate::yyjson::{write_f64, write_i64, write_raw, write_string, write_u64};

/// Appends value `index` of `data` as JSON (`VariantVisitor<JSONConverter>::Visit`).
pub(crate) fn write_variant(data: &impl VariantAccess, index: u32, out: &mut Vec<u8>) -> Result<()> {
    enum Step<'a> {
        Value(u32),
        Key(&'a [u8]),
        Byte(u8),
    }
    let mut pending = Vec::new();
    let mut next = Some(Step::Value(index));
    while let Some(step) = next {
        match step {
            Step::Byte(byte) => out.push(byte),
            Step::Key(key) => {
                write_string(out, key);
                out.push(b':');
            }
            Step::Value(index) => {
                let kind = data.type_id(index)?;
                match kind {
                    V::VariantNull => out.extend_from_slice(b"null"),
                    V::BoolTrue => out.extend_from_slice(b"true"),
                    V::BoolFalse => out.extend_from_slice(b"false"),
                    V::Array => {
                        let nested = data.nested(index)?;
                        out.push(b'[');
                        pending.push(Step::Byte(b']'));
                        for i in (0..nested.child_count).rev() {
                            pending.push(Step::Value(data.child(nested, i)?.values_index));
                            if i > 0 {
                                pending.push(Step::Byte(b','));
                            }
                        }
                    }
                    V::Object => {
                        let nested = data.nested(index)?;
                        out.push(b'{');
                        pending.push(Step::Byte(b'}'));
                        for (i, child) in data.sorted_object_children(nested)?.into_iter().enumerate().rev() {
                            pending.push(Step::Value(child.values_index));
                            pending.push(Step::Key(data.child_key(child)?));
                            if i > 0 {
                                pending.push(Step::Byte(b','));
                            }
                        }
                    }
                    V::Varchar => write_string(out, data.string(index)?),
                    _ => write_scalar(kind, &data.to_sql_value(index)?, out)?,
                }
            }
        }
        next = pending.pop();
    }
    Ok(())
}

/// The scalar cases of `JSONConverter`.
fn write_scalar(type_id: V, value: &Value, out: &mut Vec<u8>) -> Result<()> {
    match type_id {
        V::Int8 | V::Int16 | V::Int32 | V::Int64 | V::Uint8 | V::Uint16 | V::Uint32 => {
            write_i64(out, value.as_i128().unwrap_or_default() as i64);
        }
        V::Uint64 => write_u64(out, value.as_i128().unwrap_or_default() as u64),
        V::Float | V::Double => write_f64(out, value.as_f64().unwrap_or_default()),
        V::Decimal => {
            // `VisitDecimal`: `Decimal::ToString` omits the zero before the point when every
            // digit is fractional; a JSON number needs it.
            let text = value.to_varchar()?;
            let bytes = text.as_bytes();
            let negative = bytes.first() == Some(&b'-');
            if bytes.get(usize::from(negative)) == Some(&b'.') {
                let mut fixed = bytes.to_vec();
                fixed.insert(usize::from(negative), b'0');
                write_raw(out, &fixed);
            } else {
                write_raw(out, bytes);
            }
        }
        V::Int128 | V::Uint128 | V::Bignum => write_raw(out, value.to_varchar()?.as_bytes()),
        _ => write_string(out, value.to_varchar()?.as_bytes()),
    }
    Ok(())
}

/// Whether `JSONConverter` writes a value of this type as a JSON string.
fn is_json_string(type_id: V) -> bool {
    !matches!(
        type_id,
        V::VariantNull
            | V::BoolTrue
            | V::BoolFalse
            | V::Int8
            | V::Int16
            | V::Int32
            | V::Int64
            | V::Int128
            | V::Uint8
            | V::Uint16
            | V::Uint32
            | V::Uint64
            | V::Uint128
            | V::Float
            | V::Double
            | V::Decimal
            | V::Bignum
            | V::Array
            | V::Object
    )
}

/// `variant_extract_string(variant, path)` (2.0.1 `variant_extract_string.cpp`,
/// `VariantStringWriter`): a VARCHAR as is, a value JSON writes as a string as that string, any
/// other value as its JSON text; missing paths and `VARIANT_NULL` are NULL.
pub fn variant_extract_string_functions() -> roastedduck_function::ScalarFunctionSet {
    roastedduck_functions::scalar::variant_path::path_function_set(
        "variant_extract_string",
        roastedduck_types::LogicalType::VARCHAR,
        false,
        std::sync::Arc::new(|node| {
            let null = || Value::null(roastedduck_types::LogicalType::VARCHAR);
            let Some((data, index)) = node else {
                return Ok(null());
            };
            let type_id = data.type_id(index)?;
            if type_id == V::VariantNull {
                return Ok(null());
            }
            if type_id == V::Varchar {
                return Ok(Value::bytes(roastedduck_types::LogicalType::VARCHAR, data.string(index)?));
            }
            if is_json_string(type_id) {
                let text = data.to_sql_value(index)?.to_varchar()?;
                return Ok(Value::bytes(roastedduck_types::LogicalType::VARCHAR, text.as_bytes()));
            }
            let mut out = Vec::new();
            write_variant(data, index, &mut out)?;
            Ok(Value::bytes(roastedduck_types::LogicalType::VARCHAR, &out))
        }),
    )
}

/// The JSON text of every row of a VARIANT vector (NULL rows stay NULL).
pub(crate) fn variant_column_to_json(source: &Vector, rows: usize) -> Result<StrBuilder> {
    let view = VariantVectorView::new(source)?;
    let mut builder = StrBuilder::default();
    let mut buf = Vec::new();
    for row in 0..rows {
        match view.row(row) {
            Some(data) => {
                buf.clear();
                write_variant(&data, 0, &mut buf)?;
                builder.push(&buf);
            }
            None => builder.push_null(),
        }
    }
    Ok(builder)
}

/// The cast from VARIANT to JSON (`CastVariantToJSON`).
pub(crate) fn variant_to_json_cast() -> BoundCastInfo {
    BoundCastInfo::new(
        |source: &Vector, result: &mut Vector, count: usize, _: &mut CastParameters| {
            let rows = if source.is_constant() { count.min(1) } else { count };
            let builder = variant_column_to_json(source, rows)?;
            let ty = result.logical_type().clone();
            *result = builder.finish(&ty)?;
            if source.is_constant() {
                result.make_constant();
            }
            Ok(true)
        },
    )
}
