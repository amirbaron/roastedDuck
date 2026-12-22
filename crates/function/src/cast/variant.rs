//! Casts to and from VARIANT (DuckDB's `to_variant.cpp` and `from_variant.cpp`).
//!
//! Any type converts to VARIANT ([`roastedduck_types::variant::encode`]). VARIANT converts to
//! a type by reading values of the matching variant type directly, and otherwise by
//! converting the stored value back to a SQL value and casting that with the connection's casts
//! (2.0.1 `FromVariantConversionData::TryCastAs`: `Value::TryCastAs(client, ...)`). Nested
//! targets walk OBJECTs and ARRAYs, falling back to the value cast when the shape does
//! not match.

use roastedduck_common::{ByteString, Error, ErrorKind, Result, byte_format as format};
use roastedduck_types::variant::{
    self, VariantData, VariantLogicalType, VariantNested, VariantPathComponent,
};
use roastedduck_types::variant_vector::VariantVectorView;
use roastedduck_types::{LogicalType, LogicalTypeId, SelectionVector, ShreddedVariant, Value, Vector};
use std::sync::Arc;

use super::{BoundCastInfo, CastFunctionSet, CastParameters, ValueCast};

/// A fully typed cast references the SQL vector directly. There is no
/// overlay. Keep a resolved view for consumers that need the byte layout.
#[derive(Debug)]
struct TypedCast {
    source: Vector,
    resolved: Vector,
}

impl ShreddedVariant for TypedCast {
    fn resolved(&self) -> &Vector {
        &self.resolved
    }

    fn retained_buffer_bytes(&self) -> usize {
        self.source.retained_buffer_bytes() + self.resolved.retained_buffer_bytes()
    }

    fn slice(&self, sel: &SelectionVector) -> Vector {
        Vector::shredded(Arc::new(Self {
            source: self.source.slice(sel),
            resolved: self.resolved.slice(sel).flattened(sel.len()),
        }))
    }

    fn extract(&self, path: &[VariantPathComponent], count: usize) -> Result<Vector> {
        let fallback = || roastedduck_types::variant_vector::extract(&self.resolved, path, count);
        let mut value = &self.source;
        let mut rows: Vec<_> = (0..count as u32).map(Some).collect();
        for part in path {
            let VariantPathComponent::Key(key) = part else {
                return fallback();
            };
            let fields = value.logical_type().struct_children().unwrap_or_default();
            let Some(idx) = fields.iter().position(|(name, _)| name == key) else {
                return fallback();
            };
            for row in &mut rows {
                if let Some(i) = *row {
                    *row = (!value.is_null(i as usize)).then(|| value.sel().slot(i as usize) as u32);
                }
            }
            value = value
                .struct_children()
                .and_then(|fields| fields.get(idx))
                .ok_or_else(|| Error::internal("missing field of a typed VARIANT"))?;
        }
        if value.logical_type().is_nested() {
            return fallback();
        }
        materialize(&value.select_rows(&rows), count, true)
    }

    fn primitive(&self) -> Option<&Vector> {
        (!self.source.logical_type().is_nested()).then_some(&self.source)
    }
}

fn supports_shredded_cast(ty: &LogicalType) -> bool {
    if ty.id() == LogicalTypeId::Struct {
        let fields = ty.struct_children().unwrap_or_default();
        return !fields.is_empty() && fields.iter().all(|(_, child)| supports_shredded_cast(child));
    }
    variant::supports_typed_value(ty)
}

fn materialize(source: &Vector, count: usize, typed: bool) -> Result<Vector> {
    let ty = LogicalType::variant();
    let values: Vec<Value> = (0..count).map(|row| source.get_value(row)).collect();
    let encoded = variant::encode(&values, source.logical_type())?;
    let mut out = Vector::flat(ty, count);
    for (row, value) in encoded.iter().enumerate() {
        match value {
            Some(value) => out.set_value(row, value)?,
            None => out.set_null(row),
        }
    }
    if typed {
        Ok(Vector::shredded(Arc::new(TypedCast { source: source.clone(), resolved: out })))
    } else {
        Ok(out)
    }
}

/// `DefaultCasts::ImplicitToVariantCast` (`CastToVARIANT`).
pub(super) fn to_variant(source_type: &LogicalType) -> BoundCastInfo {
    let typed = supports_shredded_cast(source_type);
    BoundCastInfo::new(move |source, result, count, _| {
        if count == 0 {
            return Ok(true);
        }
        let ty = result.logical_type().clone();
        if source.is_constant() {
            let encoded = variant::encode(&[source.get_value(0)], source.logical_type())?;
            *result = match encoded.into_iter().next().flatten() {
                Some(value) => Vector::constant(&value)?,
                None => Vector::constant_null(ty),
            };
            return Ok(true);
        }
        *result = materialize(source, count, typed)?;
        Ok(true)
    })
}

/// `DefaultCasts::VariantCastSwitch`: the targets VARIANT converts to. Values that are not
/// read directly are cast with `casts` when they are bound for a connection (its ICU casts
/// and session time zone, `Value::TryCastAs(client, ...)`), else with the default casts
/// (`Value::DefaultTryCastAs`).
pub(super) fn cast_switch(casts: &CastFunctionSet, target: &LogicalType) -> Option<BoundCastInfo> {
    use LogicalTypeId as L;
    match target.id() {
        L::Boolean
        | L::TinyInt
        | L::SmallInt
        | L::Integer
        | L::BigInt
        | L::Date
        | L::Timestamp
        | L::TimestampSec
        | L::TimestampMs
        | L::TimestampNs
        | L::Double
        | L::Float
        | L::Blob
        | L::Bit
        | L::Bignum
        | L::Interval
        | L::HugeInt
        | L::Decimal
        | L::UTinyInt
        | L::USmallInt
        | L::UInteger
        | L::UBigInt
        | L::UHugeInt
        | L::Time
        | L::List
        | L::Struct
        | L::Tuple
        | L::TimeTz
        | L::TimeNs
        | L::TimestampTz
        | L::TimestampTzNs
        | L::Map
        | L::Union
        | L::Uuid
        | L::Array
        | L::Geometry
        | L::Varchar => {
            let casts = if casts.client().is_some() {
                casts.clone()
            } else {
                CastFunctionSet::new()
            };
            Some(BoundCastInfo::new(move |source, result, count, params| {
                cast_from_variant(&casts, source, result, count, params)
            }))
        }
        _ => None,
    }
}

/// One value to convert: the VARIANT it lives in and its index in `values`; `None` for
/// rows that are NULL already.
type Item<'a> = Option<(&'a VariantData, u32)>;

/// `CastFromVARIANT`.
fn cast_from_variant(
    casts: &CastFunctionSet,
    source: &Vector,
    result: &mut Vector,
    count: usize,
    params: &mut CastParameters,
) -> Result<bool> {
    let target = result.logical_type().clone();
    if let Some(typed) = source.shredded_data().and_then(|data| data.primitive())
        && typed.logical_type() == &target
    {
        *result = typed.clone();
        return Ok(true);
    }
    if !target.is_nested()
        && let Some(view) = VariantVectorView::new(source)
        && let Some(converted) = cast_primitive_in_place(casts, &view, source, &target, count)?
    {
        *result = converted;
        return Ok(true);
    }
    let rows = if source.is_constant() { count.min(1) } else { count };
    let data = (0..rows)
        .map(|row| VariantData::from_vector(source, row))
        .collect::<Result<Vec<_>>>()?;
    let items: Vec<Item<'_>> = data
        .iter()
        .map(|data| data.as_ref().map(|data| (data, 0)))
        .collect();
    let mut converter = Converter::new(casts);
    let (values, success) = converter.cast(&items, &target)?;
    let mut out = if source.is_constant() {
        match values.first() {
            Some(value) if !value.is_null() => Vector::constant(value)?,
            _ => Vector::constant_null(target.clone()),
        }
    } else {
        let mut out = Vector::flat(target.clone(), count);
        for (row, value) in values.iter().enumerate() {
            if value.is_null() {
                out.set_null(row);
            } else {
                out.set_value(row, value)?;
            }
        }
        out
    };
    std::mem::swap(result, &mut out);
    if success {
        return Ok(true);
    }
    // `FinalizeErrorMessage`: the message is used as is (no source column suffix).
    let message = format!("{} to '{target}'", converter.error);
    if !params.is_try_cast() {
        return Err(Error::new_bytes(ErrorKind::Conversion, message.into_bytes()));
    }
    let column = params.source_column.take();
    let assigned = params.assign_error_bytes(message.into_bytes());
    params.source_column = column;
    assigned?;
    Ok(false)
}

/// The SQL type of a primitive VARIANT value whose payload [`write_payload`] stores
/// as is; `None` for the others.
fn payload_type(type_id: VariantLogicalType, payload: &[u8]) -> Result<Option<LogicalType>> {
    use VariantLogicalType as V;
    Ok(Some(match type_id {
        V::BoolTrue | V::BoolFalse => LogicalType::BOOLEAN,
        V::Int8 => LogicalType::TINYINT,
        V::Int16 => LogicalType::SMALLINT,
        V::Int32 => LogicalType::INTEGER,
        V::Int64 => LogicalType::BIGINT,
        V::Int128 => LogicalType::HUGEINT,
        V::Uint8 => LogicalType::UTINYINT,
        V::Uint16 => LogicalType::USMALLINT,
        V::Uint32 => LogicalType::UINTEGER,
        V::Uint64 => LogicalType::UBIGINT,
        V::Uint128 => LogicalType::UHUGEINT,
        V::Float => LogicalType::FLOAT,
        V::Double => LogicalType::DOUBLE,
        V::Date => LogicalType::DATE,
        V::TimeMicros => LogicalType::TIME,
        V::TimeNanos => LogicalType::simple(LogicalTypeId::TimeNs),
        V::TimestampSec => LogicalType::simple(LogicalTypeId::TimestampSec),
        V::TimestampMilis => LogicalType::simple(LogicalTypeId::TimestampMs),
        V::TimestampMicros => LogicalType::TIMESTAMP,
        V::TimestampNanos => LogicalType::TIMESTAMP_NS,
        V::TimestampMicrosTz => LogicalType::TIMESTAMP_TZ,
        V::TimestampNanosTz => LogicalType::TIMESTAMP_TZ_NS,
        V::Varchar => LogicalType::VARCHAR,
        V::Blob => LogicalType::BLOB,
        V::Decimal => {
            let mut pos = 0;
            let width = variant::varint_decode(payload, &mut pos)?;
            let scale = variant::varint_decode(payload, &mut pos)?;
            let (Ok(width), Ok(scale)) = (u8::try_from(width), u8::try_from(scale)) else {
                return Ok(None);
            };
            LogicalType::decimal(width, scale)
        }
        _ => return Ok(None),
    }))
}

/// Little-endian `N` bytes at the start of `payload`.
fn fixed<const N: usize>(payload: &[u8]) -> Result<[u8; N]> {
    payload
        .get(..N)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| roastedduck_common::Error::internal("VARIANT data too short"))
}

/// Writes the payload of a primitive VARIANT value of type `type_id` into row `row` of
/// `vector`, whose type is the value's [`payload_type`] (or one of the same layout).
fn write_payload(vector: &mut Vector, row: usize, type_id: VariantLogicalType, payload: &[u8]) -> Result<()> {
    use VariantLogicalType as V;
    match type_id {
        V::BoolTrue | V::BoolFalse => vector.values_mut::<bool>()[row] = type_id == V::BoolTrue,
        V::Int8 => vector.values_mut::<i8>()[row] = i8::from_le_bytes(fixed(payload)?),
        V::Int16 => vector.values_mut::<i16>()[row] = i16::from_le_bytes(fixed(payload)?),
        V::Int32 | V::Date => vector.values_mut::<i32>()[row] = i32::from_le_bytes(fixed(payload)?),
        V::Int64
        | V::TimeMicros
        | V::TimeNanos
        | V::TimestampSec
        | V::TimestampMilis
        | V::TimestampMicros
        | V::TimestampNanos
        | V::TimestampMicrosTz
        | V::TimestampNanosTz => vector.values_mut::<i64>()[row] = i64::from_le_bytes(fixed(payload)?),
        V::Int128 => vector.values_mut::<i128>()[row] = i128::from_le_bytes(fixed(payload)?),
        V::Uint8 => vector.values_mut::<u8>()[row] = u8::from_le_bytes(fixed(payload)?),
        V::Uint16 => vector.values_mut::<u16>()[row] = u16::from_le_bytes(fixed(payload)?),
        V::Uint32 => vector.values_mut::<u32>()[row] = u32::from_le_bytes(fixed(payload)?),
        V::Uint64 => vector.values_mut::<u64>()[row] = u64::from_le_bytes(fixed(payload)?),
        V::Uint128 => vector.values_mut::<u128>()[row] = u128::from_le_bytes(fixed(payload)?),
        V::Float => vector.values_mut::<f32>()[row] = f32::from_le_bytes(fixed(payload)?),
        V::Double => vector.values_mut::<f64>()[row] = f64::from_le_bytes(fixed(payload)?),
        V::Varchar | V::Blob => {
            let mut pos = 0;
            let length = variant::varint_decode(payload, &mut pos)? as usize;
            let bytes = payload
                .get(pos..pos + length)
                .ok_or_else(|| roastedduck_common::Error::internal("VARIANT string exceeds its data"))?;
            let string = vector.add_string(bytes);
            vector.values_mut::<roastedduck_types::StringT>()[row] = string;
        }
        V::Decimal => {
            let mut pos = 0;
            let width = variant::varint_decode(payload, &mut pos)?;
            variant::varint_decode(payload, &mut pos)?;
            let data = payload
                .get(pos..)
                .ok_or_else(|| roastedduck_common::Error::internal("VARIANT decimal exceeds its data"))?;
            match width {
                0..=4 => vector.values_mut::<i16>()[row] = i16::from_le_bytes(fixed(data)?),
                5..=9 => vector.values_mut::<i32>()[row] = i32::from_le_bytes(fixed(data)?),
                10..=18 => vector.values_mut::<i64>()[row] = i64::from_le_bytes(fixed(data)?),
                _ => vector.values_mut::<i128>()[row] = i128::from_le_bytes(fixed(data)?),
            }
        }
        _ => {
            return Err(Error::new_bytes(
                ErrorKind::Internal,
                format!("VARIANT({}) payload written in place", type_id.name()).into_bytes(),
            ));
        }
    }
    Ok(())
}

/// Copies row `from_row` of the flat vector `from` into row `to_row` of `to`, of the same
/// non-nested type.
fn copy_row(from: &Vector, from_row: usize, to: &mut Vector, to_row: usize) -> Result<()> {
    use roastedduck_types::PhysicalType as P;
    if from.is_null(from_row) {
        to.set_null(to_row);
        return Ok(());
    }
    let slot = from.sel().slot(from_row);
    match from.logical_type().physical_type() {
        P::Bool => to.values_mut::<bool>()[to_row] = from.values::<bool>()[slot],
        P::Int8 => to.values_mut::<i8>()[to_row] = from.values::<i8>()[slot],
        P::Int16 => to.values_mut::<i16>()[to_row] = from.values::<i16>()[slot],
        P::Int32 => to.values_mut::<i32>()[to_row] = from.values::<i32>()[slot],
        P::Int64 => to.values_mut::<i64>()[to_row] = from.values::<i64>()[slot],
        P::Int128 => to.values_mut::<i128>()[to_row] = from.values::<i128>()[slot],
        P::UInt8 => to.values_mut::<u8>()[to_row] = from.values::<u8>()[slot],
        P::UInt16 => to.values_mut::<u16>()[to_row] = from.values::<u16>()[slot],
        P::UInt32 => to.values_mut::<u32>()[to_row] = from.values::<u32>()[slot],
        P::UInt64 => to.values_mut::<u64>()[to_row] = from.values::<u64>()[slot],
        P::UInt128 => to.values_mut::<u128>()[to_row] = from.values::<u128>()[slot],
        P::Float => to.values_mut::<f32>()[to_row] = from.values::<f32>()[slot],
        P::Double => to.values_mut::<f64>()[to_row] = from.values::<f64>()[slot],
        P::Varchar => {
            let string = to.add_string(from.string_bytes(from_row));
            to.values_mut::<roastedduck_types::StringT>()[to_row] = string;
        }
        _ => to.set_value(to_row, &from.get_value(from_row))?,
    }
    Ok(())
}

/// `CastVariantToPrimitive` over a VARIANT vector read in place: values of the target's
/// type are read directly, the others are gathered by type and cast like
/// `ConvertVariantToValue` + `DefaultTryCastAs` (one vector cast per type, which casts
/// each row like the value cast does). `None` when a row needs the general path (a value
/// type not read in place, or a failing cast, whose error the general path reports).
fn cast_primitive_in_place(
    casts: &CastFunctionSet,
    view: &VariantVectorView<'_>,
    source: &Vector,
    target: &LogicalType,
    count: usize,
) -> Result<Option<Vector>> {
    let Some(direct) = direct_type(target)
        .or_else(|| (target.id() == LogicalTypeId::Boolean).then_some(VariantLogicalType::BoolTrue))
    else {
        return Ok(None);
    };
    let decimal = target.decimal_properties();
    let rows = if source.is_constant() { count.min(1) } else { count };
    let mut out = Vector::flat(target.clone(), rows.max(1));
    // The rows to cast, by the type of their value.
    let mut gathers: Vec<(LogicalType, Vec<usize>)> = Vec::new();
    for row in 0..rows {
        if !view.is_valid(row) {
            out.set_null(row);
            continue;
        }
        let slot = view.slot(row);
        let type_id = view.type_id(slot, 0)?;
        if type_id.is_nested() {
            return Ok(None);
        }
        let payload = view.payload(slot, 0)?;
        let Some(value_type) = payload_type(type_id, payload)? else {
            return Ok(None);
        };
        let matches = match direct {
            VariantLogicalType::BoolTrue => {
                matches!(
                    type_id,
                    VariantLogicalType::BoolTrue | VariantLogicalType::BoolFalse
                )
            }
            VariantLogicalType::Decimal => {
                type_id == VariantLogicalType::Decimal && value_type.decimal_properties() == decimal
            }
            direct => type_id == direct,
        };
        if matches {
            write_payload(&mut out, row, type_id, payload)?;
            continue;
        }
        match gathers.iter_mut().find(|(ty, _)| *ty == value_type) {
            Some((_, gathered)) => gathered.push(row),
            None => gathers.push((value_type, vec![row])),
        }
    }
    for (value_type, gathered) in gathers {
        let mut values = Vector::flat(value_type, gathered.len());
        for (index, &row) in gathered.iter().enumerate() {
            let slot = view.slot(row);
            write_payload(&mut values, index, view.type_id(slot, 0)?, view.payload(slot, 0)?)?;
        }
        let mut params = CastParameters::try_cast();
        let casted = super::value::cast_vector(casts, &values, target, gathered.len(), &mut params)?;
        if params.error_message().is_some() {
            return Ok(None);
        }
        for (index, &row) in gathered.iter().enumerate() {
            copy_row(&casted, index, &mut out, row)?;
        }
    }
    if source.is_constant() {
        out.make_constant();
    }
    Ok(Some(out))
}

/// `Value::TryCastAs`: the value cast to `target`, or `None` if the cast fails. Like 2.0.1's
/// (which only turns a false `TryCast` into `nullopt`), errors other than a failed conversion,
/// such as binding the cast of an OBJECT with keys that differ only by case to a STRUCT
/// (Not implemented), are raised.
fn try_cast_value(value: &Value, casts: &CastFunctionSet, target: &LogicalType) -> Result<Option<Value>> {
    match value.try_cast_as(casts, target, false) {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == ErrorKind::Conversion => Ok(None),
        Err(error) => Err(error),
    }
}

/// The conversion state shared by all rows (`FromVariantConversionData`).
struct Converter<'c> {
    /// The casts values are cast with (`TryCastAs`).
    casts: &'c CastFunctionSet,
    /// The error of the conversion, if unsuccessful.
    error: ByteString,
}

/// The variant type a target type reads directly, if any.
fn direct_type(target: &LogicalType) -> Option<VariantLogicalType> {
    use LogicalTypeId as L;
    use VariantLogicalType as V;
    Some(match target.id() {
        L::TinyInt => V::Int8,
        L::SmallInt => V::Int16,
        L::Integer => V::Int32,
        L::BigInt => V::Int64,
        L::HugeInt => V::Int128,
        L::UTinyInt => V::Uint8,
        L::USmallInt => V::Uint16,
        L::UInteger => V::Uint32,
        L::UBigInt => V::Uint64,
        L::UHugeInt => V::Uint128,
        L::Float => V::Float,
        L::Double => V::Double,
        L::Date => V::Date,
        L::Timestamp => V::TimestampMicros,
        L::TimestampMs => V::TimestampMilis,
        L::TimestampSec => V::TimestampSec,
        L::TimestampNs => V::TimestampNanos,
        L::Blob => V::Blob,
        L::Geometry => V::Geometry,
        L::Varchar => V::Varchar,
        L::Interval => V::Interval,
        L::Decimal => V::Decimal,
        L::Time => V::TimeMicros,
        L::TimeNs => V::TimeNanos,
        L::TimeTz => V::TimeMicrosTz,
        L::TimestampTz => V::TimestampMicrosTz,
        L::TimestampTzNs => V::TimestampNanosTz,
        L::Uuid => V::Uuid,
        L::Bit => V::Bitstring,
        L::Bignum => V::Bignum,
        _ => return None,
    })
}

/// The non-NULL OBJECT/ARRAY data of the items (`VariantUtils::CollectNestedData`):
/// VARIANT NULLs become invalid; the first item of another type fails the collection.
fn collect_nested(
    items: &[Item<'_>],
    expected: VariantLogicalType,
) -> Result<std::result::Result<Vec<Option<VariantNested>>, VariantLogicalType>> {
    let mut nested = Vec::with_capacity(items.len());
    let mut wrong_type = None;
    for item in items {
        let Some((data, index)) = *item else {
            nested.push(None);
            continue;
        };
        let type_id = data.type_id(index)?;
        if type_id == VariantLogicalType::VariantNull {
            nested.push(None);
            continue;
        }
        if type_id != expected {
            wrong_type.get_or_insert(type_id);
            nested.push(None);
            continue;
        }
        nested.push(Some(data.nested(index)?));
    }
    Ok(match wrong_type {
        Some(wrong) => Err(wrong),
        None => Ok(nested),
    })
}

impl<'c> Converter<'c> {
    fn new(casts: &'c CastFunctionSet) -> Self {
        Self {
            casts,
            error: ByteString::default(),
        }
    }

    /// `CastVariant`: converts the items to `target`, returning one value per item and
    /// whether every item converted.
    fn cast(&mut self, items: &[Item<'_>], target: &LogicalType) -> Result<(Vec<Value>, bool)> {
        use LogicalTypeId as L;
        if !target.is_nested() {
            return self.cast_primitive(items, target);
        }
        let converted = match target.id() {
            L::Struct => self.convert_struct(items, target)?,
            L::Tuple => self.convert_tuple(items, target)?,
            L::List | L::Map => self.convert_list(items, target)?,
            L::Array => self.convert_array(items, target)?,
            L::Union => {
                self.error = "Can't convert VARIANT".into();
                return Ok((vec![Value::null(target.clone()); items.len()], false));
            }
            _ => {
                self.error = format!("Nested type: '{target}' not handled, can't convert VARIANT");
                return Ok((vec![Value::null(target.clone()); items.len()], false));
            }
        };
        if let Some(mut values) = converted {
            if target.id() == L::Map {
                let success = self.verify_maps(&mut values);
                return Ok((values, success));
            }
            return Ok((values, true));
        }
        // Fall back to converting each value and casting it. Unlike the primitive path, every
        // failure here is a failed conversion: the nested converters (`ConvertVariantToStruct`,
        // ...) report shapes that do not match, so a cast that cannot bind (a STRUCT without a
        // matching member) gives their error, not the binder's.
        let mut all_valid = true;
        let mut values = Vec::with_capacity(items.len());
        // A VARIANT map is an array of entry objects. Retry the LIST
        // conversion per row, since LIST -> MAP is not a normal SQL cast.
        let entries = if target.id() == L::Map {
            target.child_type().cloned().map(LogicalType::list)
        } else {
            None
        };
        for item in items {
            let value = match item {
                Some((data, index)) => data.to_sql_value(*index)?,
                None => Value::null(LogicalType::SQLNULL),
            };
            if let Ok(value) = value.try_cast_as(self.casts, entries.as_ref().unwrap_or(target), false) {
                values.push(value.reinterpret(target.clone()));
            } else {
                values.push(Value::null(target.clone()));
                all_valid = false;
            }
        }
        if entries.is_some() {
            all_valid &= self.verify_maps(&mut values);
        }
        Ok((values, all_valid))
    }

    /// Check keys after conversion, since distinct inputs can cast to the
    /// same key. Preserve both entry order and the other rows of a `TRY_CAST`.
    fn verify_maps(&mut self, maps: &mut [Value]) -> bool {
        let mut valid = true;
        for map in maps {
            let Some(entries) = map.children() else {
                continue;
            };
            let mut keys = Vec::with_capacity(entries.len());
            for entry in entries {
                let Some(key) = entry.children().and_then(|fields| fields.first()) else {
                    break;
                };
                if key.is_null() {
                    break;
                }
                keys.push(key);
            }
            if keys.len() == entries.len() {
                // SQL equality treats both signs of zero as one key. Value's
                // structural equality compares their bit patterns instead.
                keys.sort_unstable_by(|a, b| a.compare_not_distinct(b).unwrap_or(std::cmp::Ordering::Equal));
                if !keys
                    .windows(2)
                    .any(|pair| pair[0].compare_not_distinct(pair[1]) == Some(std::cmp::Ordering::Equal))
                {
                    continue;
                }
                self.set_error_if_empty(super::map_keys::DUPLICATE_KEY.into());
            } else {
                self.set_error_if_empty(super::map_keys::NULL_KEY.into());
            }
            *map = Value::null(map.logical_type().clone());
            valid = false;
        }
        valid
    }

    /// `CastVariantToPrimitive`.
    fn cast_primitive(&mut self, items: &[Item<'_>], target: &LogicalType) -> Result<(Vec<Value>, bool)> {
        let Some(direct) = direct_type(target)
            .or_else(|| (target.id() == LogicalTypeId::Boolean).then_some(VariantLogicalType::BoolTrue))
        else {
            self.error = "Can't convert VARIANT".into();
            return Ok((vec![Value::null(target.clone()); items.len()], false));
        };
        let mut all_valid = true;
        let mut values = Vec::with_capacity(items.len());
        for item in items {
            let Some((data, index)) = *item else {
                values.push(Value::null(target.clone()));
                continue;
            };
            let type_id = data.type_id(index)?;
            if !type_id.is_nested() {
                let matches = match direct {
                    VariantLogicalType::BoolTrue => {
                        matches!(
                            type_id,
                            VariantLogicalType::BoolTrue | VariantLogicalType::BoolFalse
                        )
                    }
                    VariantLogicalType::Decimal if type_id == VariantLogicalType::Decimal => {
                        let (width, scale, _) = data.decimal(index)?;
                        let expected = target.decimal_properties().unwrap_or_default();
                        if (width, scale) == (u32::from(expected.0), u32::from(expected.1)) {
                            true
                        } else {
                            self.error = format!("Can't convert from VARIANT(DECIMAL({width}, {scale}))");
                            false
                        }
                    }
                    direct => type_id == direct,
                };
                if matches {
                    values.push(data.to_sql_value(index)?.reinterpret(target.clone()));
                    continue;
                }
                if type_id != VariantLogicalType::Decimal || direct != VariantLogicalType::Decimal {
                    self.set_error_if_empty(format!("Can't convert from VARIANT({})", type_id.name()));
                }
            }
            let value = data.to_sql_value(index)?;
            if let Some(converted) = try_cast_value(&value, self.casts, target)? {
                values.push(converted);
            } else {
                let text = value.to_varchar()?;
                self.error = format!("Can't convert VARIANT({}) value '{text}'", type_id.name());
                values.push(Value::null(target.clone()));
                all_valid = false;
            }
        }
        Ok((values, all_valid))
    }

    fn set_error_if_empty(&mut self, message: ByteString) {
        if self.error.is_empty() {
            self.error = message;
        }
    }

    /// `ConvertVariantToStruct`; `None` if the items do not have the shape of `target`.
    fn convert_struct(&mut self, items: &[Item<'_>], target: &LogicalType) -> Result<Option<Vec<Value>>> {
        let nested = match collect_nested(items, VariantLogicalType::Object)? {
            Ok(nested) => nested,
            Err(wrong) => {
                self.error = format!(
                    "Expected to find VARIANT(OBJECT), found VARIANT({}) instead, can't convert",
                    wrong.name()
                );
                return Ok(None);
            }
        };
        let fields = target.struct_children().unwrap_or_default();
        let mut columns = Vec::with_capacity(fields.len());
        for (name, field_type) in fields {
            let component = VariantPathComponent::Key(name.clone());
            let mut child_items = Vec::with_capacity(items.len());
            for (item, nested) in items.iter().zip(&nested) {
                let (Some((data, _)), Some(nested)) = (item, nested) else {
                    child_items.push(None);
                    continue;
                };
                let Some(child) = data.find_child(*nested, &component)? else {
                    // 2.0.1 `ConvertVariantToStruct` sorts the keys of the message.
                    let mut keys = data.object_keys(*nested)?;
                    keys.sort_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
                    self.error = format!(
                        "VARIANT(OBJECT({})) is missing key '{name}'",
                        ByteString::join(&keys, ",")
                    );
                    return Ok(None);
                };
                child_items.push(Some((*data, child)));
            }
            let (values, success) = self.cast(&child_items, field_type)?;
            if !success {
                return Ok(None);
            }
            columns.push(values);
        }
        let values = nested
            .iter()
            .enumerate()
            .map(|(row, nested)| match nested {
                Some(_) => Value::from_children(
                    target.clone(),
                    columns.iter().map(|column| column[row].clone()).collect(),
                ),
                None => Value::null(target.clone()),
            })
            .collect();
        Ok(Some(values))
    }

    /// `ConvertVariantToTuple`: a TUPLE reads an ARRAY positionally; `None` if the items do not
    /// have the shape of `target`.
    fn convert_tuple(&mut self, items: &[Item<'_>], target: &LogicalType) -> Result<Option<Vec<Value>>> {
        let Some(children) = self.array_children(items)? else {
            return Ok(None);
        };
        let fields = target.struct_children().unwrap_or_default();
        let mut columns = Vec::with_capacity(fields.len());
        for (index, (_, field_type)) in fields.iter().enumerate() {
            let mut child_items = Vec::with_capacity(items.len());
            for elements in &children {
                let Some(elements) = elements else {
                    child_items.push(None);
                    continue;
                };
                let Some(element) = elements.get(index) else {
                    self.error =
                        format!("VARIANT(ARRAY) is missing element at index {index}, can't convert to TUPLE");
                    return Ok(None);
                };
                child_items.push(*element);
            }
            let (values, success) = self.cast(&child_items, field_type)?;
            if !success {
                return Ok(None);
            }
            columns.push(values);
        }
        let values = children
            .iter()
            .enumerate()
            .map(|(row, elements)| match elements {
                Some(_) => Value::from_children(
                    target.clone(),
                    columns.iter().map(|column| column[row].clone()).collect(),
                ),
                None => Value::null(target.clone()),
            })
            .collect();
        Ok(Some(values))
    }

    /// The element items of each ARRAY item.
    fn array_children<'a>(&mut self, items: &[Item<'a>]) -> Result<Option<Vec<Option<Vec<Item<'a>>>>>> {
        let nested = match collect_nested(items, VariantLogicalType::Array)? {
            Ok(nested) => nested,
            Err(wrong) => {
                self.error = format!(
                    "Expected to find VARIANT(ARRAY), found VARIANT({}) instead, can't convert",
                    wrong.name()
                );
                return Ok(None);
            }
        };
        items
            .iter()
            .zip(nested)
            .map(|(item, nested)| {
                let (Some((data, _)), Some(nested)) = (item, nested) else {
                    return Ok(None);
                };
                (0..nested.child_count)
                    .map(|index| Ok(Some((*data, data.child(nested, index)?.values_index))))
                    .collect::<Result<Vec<_>>>()
                    .map(Some)
            })
            .collect::<Result<Vec<_>>>()
            .map(Some)
    }

    /// `ConvertVariantToList` (also for MAP, whose entries are OBJECTs with `key` and
    /// `value` fields).
    fn convert_list(&mut self, items: &[Item<'_>], target: &LogicalType) -> Result<Option<Vec<Value>>> {
        let Some(children) = self.array_children(items)? else {
            return Ok(None);
        };
        let child_type = target.child_type().cloned().unwrap_or(LogicalType::SQLNULL);
        let mut values = Vec::with_capacity(items.len());
        for elements in children {
            let Some(elements) = elements else {
                values.push(Value::null(target.clone()));
                continue;
            };
            let (converted, success) = self.cast(&elements, &child_type)?;
            if !success {
                return Ok(None);
            }
            values.push(Value::from_children(target.clone(), converted));
        }
        Ok(Some(values))
    }

    /// `ConvertVariantToArray`.
    fn convert_array(&mut self, items: &[Item<'_>], target: &LogicalType) -> Result<Option<Vec<Value>>> {
        let Some(children) = self.array_children(items)? else {
            return Ok(None);
        };
        let (child_type, size) = target
            .array_child()
            .map_or((LogicalType::SQLNULL, 0), |(child, size)| (child.clone(), size));
        if let Some(found) = children
            .iter()
            .flatten()
            .map(Vec::len)
            .find(|&length| length != size as usize)
        {
            self.error = format!("Array size '{size}' was expected, found '{found}', can't convert VARIANT");
            return Ok(None);
        }
        let mut values = Vec::with_capacity(items.len());
        for elements in children {
            let Some(elements) = elements else {
                values.push(Value::null(target.clone()));
                continue;
            };
            let (converted, success) = self.cast(&elements, &child_type)?;
            if !success {
                return Ok(None);
            }
            values.push(Value::from_children(target.clone(), converted));
        }
        Ok(Some(values))
    }
}
