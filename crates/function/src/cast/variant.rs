//! Casts to and from VARIANT (DuckDB's `to_variant.cpp` and `from_variant.cpp`).
//!
//! Any type converts to VARIANT ([`variant::encode_vector`]). VARIANT converts to a type by
//! reading values of the matching variant type directly, and otherwise by converting the stored
//! value back to a SQL value and casting that with the connection's casts (2.0.1
//! `FromVariantConversionData::TryCastAs`: `Value::TryCastAs(client, ...)`). Nested targets walk
//! OBJECTs and ARRAYs, falling back to the value cast when the shape does not match.

use std::sync::Arc;

use roastedduck_common::{ByteString, Error, ErrorKind, Result, byte_format as format};
use roastedduck_types::variant::{
    self, VariantAccess, VariantLogicalType, VariantNested, VariantPathComponent,
};
use roastedduck_types::variant_normalizer::VariantNormalizer;
use roastedduck_types::variant_text::write_nested_text;
use roastedduck_types::variant_vector::{VariantRow, VariantVectorView};
use roastedduck_types::vector_ops::copy_rows;
use roastedduck_types::{
    ListEntry, LogicalType, LogicalTypeId, PhysicalType, StringVectorBuilder, TypedVariants, Value, Vector,
};

use super::map_keys;
use super::{BoundCastInfo, CastFunctionSet, CastParameters, ValueCast};

/// `DefaultCasts::ImplicitToVariantCast` (`CastToVARIANT`).
pub(super) fn to_variant(source_type: &LogicalType) -> BoundCastInfo {
    let typed = TypedVariants::supports(source_type);
    BoundCastInfo::new(move |source, result, count, _| {
        if count == 0 {
            return Ok(true);
        }
        *result = if source.is_constant() {
            let mut constant = variant::encode_vector(source, 1)?;
            constant.make_constant();
            constant
        } else if typed {
            Vector::shredded(Arc::new(TypedVariants::new(source.clone(), count)?))
        } else {
            variant::encode_vector(source, count)?
        };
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

/// `CastFromVARIANT`.
fn cast_from_variant(
    casts: &CastFunctionSet,
    source: &Vector,
    result: &mut Vector,
    count: usize,
    params: &mut CastParameters,
) -> Result<bool> {
    let target = result.logical_type().clone();
    if let Some(typed) = source.shredded_data().and_then(|data| data.primitive()) {
        if typed.logical_type() == &target {
            *result = typed.clone();
            return Ok(true);
        }
        // All values have the same type, so they are cast at once. Failures are reported below.
        let mut params = CastParameters::try_cast();
        if !target.is_nested()
            && let Ok(converted) = super::value::cast_vector(casts, typed, &target, count, &mut params)
            && params.error_message().is_none()
        {
            *result = converted;
            return Ok(true);
        }
    }
    let view = VariantVectorView::new(source)?;
    let rows = if source.is_constant() { count.min(1) } else { count };
    let items: Vec<Item> = (0..rows)
        .map(|row| (!view.is_null(row)).then_some((row as u32, 0)))
        .collect();
    let mut converter = Converter {
        casts,
        source: &view,
        columnwise: true,
        error: ByteString::default(),
    };
    let (mut converted, mut success) = converter.cast(&items, &target)?;
    if !success {
        converter.columnwise = false;
        converter.error = ByteString::default();
        (converted, success) = converter.cast(&items, &target)?;
    }
    if source.is_constant() {
        converted.make_constant();
    }
    *result = converted;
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

/// The variant type a target type reads directly, if any; `BOOL_TRUE` for both BOOLEANs.
fn direct_type(target: &LogicalType) -> Option<VariantLogicalType> {
    use LogicalTypeId as L;
    use VariantLogicalType as V;
    Some(match target.id() {
        L::Boolean => V::BoolTrue,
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

/// One value to convert: the row of the VARIANT it is in and its index there; `None` for a NULL.
type Item = Option<(u32, u32)>;

/// The conversion state shared by all values (`FromVariantConversionData`).
struct Converter<'a> {
    /// The casts values are cast with (`TryCastAs`).
    casts: &'a CastFunctionSet,
    source: &'a VariantVectorView<'a>,
    /// Whether to convert whole columns at once and to give up at the first value that does not
    /// convert that way. Otherwise values are converted one by one, and lists row by row, so
    /// that a value which does not fit only changes how its own row converts, and so that the
    /// error is the one of DuckDB.
    columnwise: bool,
    /// The error of the conversion, if unsuccessful.
    error: ByteString,
}

/// The scalars of one type among the items to convert.
struct ScalarGroup {
    type_id: VariantLogicalType,
    ty: LogicalType,
    /// Their positions in the items.
    positions: Vec<u32>,
}

/// Rows of `target` that are all NULL.
fn all_null(target: &LogicalType, count: usize) -> Vector {
    let mut result = Vector::flat(target.clone(), count.max(1));
    result.set_rows_null(&(0..count).collect::<Vec<_>>());
    result
}

/// Row `position` of `values` becomes row `rows[position]` of `out`, a flat vector of the same
/// scalar type.
fn scatter(values: &Vector, rows: &[u32], out: &mut Vector) {
    fn copy<const N: usize>(values: &Vector, rows: &[u32], out: &mut Vector) {
        let sel = values.sel();
        let (source, _) = values.data_bytes().as_chunks::<N>();
        let (target, _) = out.data_bytes_mut().as_chunks_mut::<N>();
        for (position, &row) in rows.iter().enumerate() {
            target[row as usize] = source[sel.slot(position)];
        }
    }
    match values.logical_type().physical_type().size() {
        1 => copy::<1>(values, rows, out),
        2 => copy::<2>(values, rows, out),
        4 => copy::<4>(values, rows, out),
        8 => copy::<8>(values, rows, out),
        _ => copy::<16>(values, rows, out),
    }
    if values.logical_type().physical_type() == PhysicalType::Varchar {
        out.add_heap_references(values);
    }
    let nulls: Vec<usize> = (0..rows.len())
        .filter(|&position| values.is_null(position))
        .map(|position| rows[position] as usize)
        .collect();
    out.set_rows_null(&nulls);
}

impl<'a> Converter<'a> {
    /// The VARIANT in row `row`, which is not NULL.
    #[inline]
    fn variant(&self, row: u32) -> Result<VariantRow<'a>> {
        self.source
            .row(row as usize)
            .ok_or_else(|| Error::internal("NULL VARIANT converted"))
    }

    /// The items, which are scalars of type `type_id` or NULL, as a flat vector of their SQL
    /// type `ty`.
    fn read(&self, items: &[Item], type_id: VariantLogicalType, ty: &LogicalType) -> Result<Vector> {
        fn read_fixed<const N: usize>(
            out: &mut Vector,
            items: &[Item],
            read: impl Fn(u32, u32) -> Result<[u8; N]>,
        ) -> Result<()> {
            let (slots, _) = out.data_bytes_mut().as_chunks_mut::<N>();
            for (slot, item) in slots.iter_mut().zip(items) {
                if let Some((row, index)) = *item {
                    *slot = read(row, index)?;
                }
            }
            Ok(())
        }
        let physical = ty.physical_type();
        if physical == PhysicalType::Varchar {
            let mut strings = StringVectorBuilder::default();
            for item in items {
                match *item {
                    Some((row, index)) => strings.push(self.variant(row)?.string(index)?),
                    None => strings.push_null(),
                }
            }
            return Ok(strings.finish(ty.clone()));
        }
        let mut out = Vector::flat(ty.clone(), items.len().max(1));
        if physical == PhysicalType::Bool {
            read_fixed(&mut out, items, |row, index| {
                let value = self.variant(row)?.type_id(index)?;
                Ok([u8::from(value == VariantLogicalType::BoolTrue)])
            })?;
        } else if type_id == VariantLogicalType::Decimal {
            let read = |row, index| Ok(self.variant(row)?.decimal(index)?.2);
            match physical.size() {
                2 => read_fixed(&mut out, items, |row, index| {
                    Ok((read(row, index)? as i16).to_le_bytes())
                }),
                4 => read_fixed(&mut out, items, |row, index| {
                    Ok((read(row, index)? as i32).to_le_bytes())
                }),
                8 => read_fixed(&mut out, items, |row, index| {
                    Ok((read(row, index)? as i64).to_le_bytes())
                }),
                _ => read_fixed(&mut out, items, |row, index| Ok(read(row, index)?.to_le_bytes())),
            }?;
        } else {
            match physical.size() {
                1 => read_fixed::<1>(&mut out, items, |row, index| self.variant(row)?.fixed(index)),
                2 => read_fixed::<2>(&mut out, items, |row, index| self.variant(row)?.fixed(index)),
                4 => read_fixed::<4>(&mut out, items, |row, index| self.variant(row)?.fixed(index)),
                8 => read_fixed::<8>(&mut out, items, |row, index| self.variant(row)?.fixed(index)),
                _ => read_fixed::<16>(&mut out, items, |row, index| self.variant(row)?.fixed(index)),
            }?;
        }
        out.set_rows_null(&null_positions(items));
        Ok(out)
    }

    /// `CastVariant`: converts the items to `target`, returning one row per item and whether
    /// every item converted.
    fn cast(&mut self, items: &[Item], target: &LogicalType) -> Result<(Vector, bool)> {
        use LogicalTypeId as L;
        if target.is_json_type() && self.casts.has_registered_cast(&LogicalType::variant(), target) {
            return self.cast_json(items, target);
        }
        if !target.is_nested() {
            return self.cast_scalars(items, target);
        }
        let converted = match target.id() {
            L::Struct => self.convert_struct(items, target)?,
            L::Tuple => self.convert_tuple(items, target)?,
            L::List | L::Map => self.convert_list(items, target)?,
            L::Array => self.convert_array(items, target)?,
            L::Union => {
                self.error = "Can't convert VARIANT".into();
                return Ok((all_null(target, items.len()), false));
            }
            _ => {
                self.error = format!("Nested type: '{target}' not handled, can't convert VARIANT");
                return Ok((all_null(target, items.len()), false));
            }
        };
        if let Some(mut values) = converted {
            let success = target.id() != L::Map || self.verify_maps(&mut values, items.len());
            return Ok((values, success));
        }
        if self.columnwise {
            return Ok((all_null(target, items.len()), false));
        }
        // Fall back to converting each value and casting it. Unlike in the scalar path, a cast
        // that the binder refuses (of a STRUCT without a matching member) is a failed conversion
        // here: the nested converters (`ConvertVariantToStruct`, ...) report shapes that do not
        // match.
        let mut all_valid = true;
        let mut values = all_null(target, items.len());
        // A VARIANT map is an array of entry objects. Retry the LIST
        // conversion per row, since LIST -> MAP is not a normal SQL cast.
        let entries = if target.id() == L::Map {
            target.child_type().cloned().map(LogicalType::list)
        } else {
            None
        };
        for (position, item) in items.iter().enumerate() {
            let value = match *item {
                Some((row, index)) => self.variant(row)?.to_sql_value(index)?,
                None => Value::null(LogicalType::SQLNULL),
            };
            match value.try_cast_as(self.casts, entries.as_ref().unwrap_or(target), false) {
                Ok(value) if value.is_null() => {}
                Ok(value) => values.set_value(position, &value.reinterpret(target.clone()))?,
                Err(error) if matches!(error.kind(), ErrorKind::Conversion | ErrorKind::Binder) => {
                    all_valid = false;
                }
                Err(error) => return Err(error),
            }
        }
        if entries.is_some() {
            all_valid &= self.verify_maps(&mut values, items.len());
        }
        Ok((values, all_valid))
    }

    /// Check keys after conversion, since distinct inputs can cast to the
    /// same key. Preserve both entry order and the other rows of a `TRY_CAST`.
    fn verify_maps(&mut self, maps: &mut Vector, count: usize) -> bool {
        let mut invalid = Vec::new();
        let keys = maps
            .list_child()
            .and_then(|(entries, _)| entries.struct_children()?.first());
        if let Some(keys) = keys {
            let entries = maps.values::<ListEntry>();
            let mut scratch = Vec::new();
            for (row, &entry) in entries[..count].iter().enumerate() {
                if !maps.validity().is_valid(row) {
                    continue;
                }
                if let Some(reason) = map_keys::invalid_reason(keys, entry, &mut scratch) {
                    if self.error.is_empty() {
                        self.error = reason.into();
                    }
                    invalid.push(row);
                }
            }
        }
        maps.set_rows_null(&invalid);
        invalid.is_empty()
    }

    /// `CastVariantToJSON`, which the JSON extension registers: every value has a JSON text, also
    /// a VARIANT NULL.
    fn cast_json(&self, items: &[Item], target: &LogicalType) -> Result<(Vector, bool)> {
        let ty = LogicalType::variant();
        let mut variants = VariantNormalizer::with_capacity(items.len());
        for item in items {
            match *item {
                Some((row, index)) => {
                    variants.start_row();
                    variants.visit(&self.variant(row)?, index)?;
                }
                None => variants.push_null(),
            }
        }
        let mut texts = all_null(target, items.len());
        let success = self.casts.get_cast_function(&ty, target)?.execute(
            &variants.finish(&ty),
            &mut texts,
            items.len(),
            &mut CastParameters::try_cast(),
        )?;
        Ok((texts, success))
    }

    /// `CastVariantToPrimitive`.
    fn cast_scalars(&mut self, items: &[Item], target: &LogicalType) -> Result<(Vector, bool)> {
        let Some(direct) = direct_type(target) else {
            self.error = "Can't convert VARIANT".into();
            return Ok((all_null(target, items.len()), false));
        };
        if self.columnwise {
            return Ok(match self.cast_scalar_groups(items, target, direct)? {
                Some(values) => (values, true),
                None => (all_null(target, items.len()), false),
            });
        }
        let mut all_valid = true;
        let mut values = all_null(target, items.len());
        for (position, item) in items.iter().enumerate() {
            let Some((row, index)) = *item else {
                continue;
            };
            let data = self.variant(row)?;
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
                    values.set_value(position, &data.to_sql_value(index)?.reinterpret(target.clone()))?;
                    continue;
                }
                if (type_id != VariantLogicalType::Decimal || direct != VariantLogicalType::Decimal)
                    && self.error.is_empty()
                {
                    self.error = format!("Can't convert from VARIANT({})", type_id.name());
                }
            }
            let value = data.to_sql_value(index)?;
            match try_cast_value(&value, self.casts, target)? {
                Some(converted) if converted.is_null() => {}
                Some(converted) => values.set_value(position, &converted)?,
                None => {
                    // Like `Value::ToString`, this fails for OBJECTs with keys that differ only
                    // by case.
                    let text = if type_id.is_nested() {
                        value.try_cast_as(&CastFunctionSet::new(), &LogicalType::VARCHAR, false)?
                    } else {
                        value
                    };
                    let text = text.to_varchar()?;
                    self.error = format!("Can't convert VARIANT({}) value '{text}'", type_id.name());
                    all_valid = false;
                }
            }
        }
        Ok((values, all_valid))
    }

    /// Converts the items to the scalar type `target`, whose values have the type `direct` in a
    /// VARIANT: those of other types are cast one type after the other, which casts each value
    /// like `Value::TryCastAs` does. `None` if one of them does not convert.
    fn cast_scalar_groups(
        &self,
        items: &[Item],
        target: &LogicalType,
        direct: VariantLogicalType,
    ) -> Result<Option<Vector>> {
        let mut groups: Vec<ScalarGroup> = Vec::new();
        let mut nested: Vec<u32> = Vec::new();
        let mut nulls: Vec<usize> = Vec::new();
        for (position, item) in items.iter().enumerate() {
            let Some((row, index)) = *item else {
                nulls.push(position);
                continue;
            };
            let data = self.variant(row)?;
            let type_id = match data.type_id(index)? {
                VariantLogicalType::VariantNull => {
                    nulls.push(position);
                    continue;
                }
                VariantLogicalType::Object | VariantLogicalType::Array => {
                    nested.push(position as u32);
                    continue;
                }
                VariantLogicalType::BoolFalse => VariantLogicalType::BoolTrue,
                type_id => type_id,
            };
            let decimal = if type_id == VariantLogicalType::Decimal {
                let (width, scale, _) = data.decimal(index)?;
                let scale = u8::try_from(scale).map_err(|_| Error::internal("VARIANT decimal scale"))?;
                Some((width as u8, scale))
            } else {
                None
            };
            // Rows often have the type of the row before.
            let group = groups.iter_mut().rev().find(|group| {
                group.type_id == type_id && (decimal.is_none() || group.ty.decimal_properties() == decimal)
            });
            if let Some(group) = group {
                group.positions.push(position as u32);
                continue;
            }
            let ty = match decimal {
                Some((width, scale)) => LogicalType::decimal(width, scale),
                None => type_id
                    .sql_type()
                    .ok_or_else(|| Error::internal("scalar VARIANT without a type"))?,
            };
            groups.push(ScalarGroup {
                type_id,
                ty,
                positions: vec![position as u32],
            });
        }
        let convert = |items: &[Item], group: &ScalarGroup| -> Result<Option<Vector>> {
            let values = self.read(items, group.type_id, &group.ty)?;
            let is_direct = group.type_id == direct
                && (direct != VariantLogicalType::Decimal
                    || group.ty.decimal_properties() == target.decimal_properties());
            if is_direct {
                return Ok(Some(values.reinterpret(target.clone())?));
            }
            let mut params = CastParameters::try_cast();
            let converted = super::value::cast_vector(self.casts, &values, target, items.len(), &mut params)?;
            Ok(params.error_message().is_none().then_some(converted))
        };
        if let [group] = groups.as_slice()
            && nested.is_empty()
        {
            let mut items = items.to_vec();
            for position in nulls {
                items[position] = None;
            }
            return convert(&items, group);
        }
        let mut out = Vector::flat(target.clone(), items.len().max(1));
        for group in &groups {
            let items: Vec<Item> = group
                .positions
                .iter()
                .map(|&position| items[position as usize])
                .collect();
            let Some(values) = convert(&items, group)? else {
                return Ok(None);
            };
            scatter(&values, &group.positions, &mut out);
        }
        if !nested.is_empty() {
            let Some(values) = self.cast_nested(items, &nested, target)? else {
                return Ok(None);
            };
            scatter(&values, &nested, &mut out);
        }
        out.set_rows_null(&nulls);
        Ok(Some(out))
    }

    /// The items at `positions`, which are OBJECTs and ARRAYs, as values of the scalar type
    /// `target`; `None` if one does not convert.
    fn cast_nested(&self, items: &[Item], positions: &[u32], target: &LogicalType) -> Result<Option<Vector>> {
        let item =
            |position: u32| items[position as usize].ok_or_else(|| Error::internal("NULL VARIANT converted"));
        let cast = |row, index| -> Result<Option<Value>> {
            let value = self.variant(row)?.to_sql_value(index)?;
            try_cast_value(&value, self.casts, target)
        };
        if target.id() == LogicalTypeId::Varchar {
            let mut texts = StringVectorBuilder::default();
            for &position in positions {
                let (row, index) = item(position)?;
                let start = texts.buffer().len();
                if !write_nested_text(&self.variant(row)?, index, texts.buffer())? {
                    texts.buffer().truncate(start);
                    let Some(text) = cast(row, index)? else {
                        return Ok(None);
                    };
                    texts
                        .buffer()
                        .extend_from_slice(text.as_bytes().unwrap_or_default());
                }
                texts.finish_row();
            }
            return Ok(Some(texts.finish(target.clone())));
        }
        let mut values = Vector::flat(target.clone(), positions.len());
        for (index, &position) in positions.iter().enumerate() {
            let (row, value_index) = item(position)?;
            let Some(value) = cast(row, value_index)? else {
                return Ok(None);
            };
            values.set_value(index, &value)?;
        }
        Ok(Some(values))
    }

    /// The non-NULL OBJECT/ARRAY data of the items (`VariantUtils::CollectNestedData`):
    /// VARIANT NULLs become invalid. An item of another type fails the collection, `None`.
    fn collect_nested(
        &mut self,
        items: &[Item],
        expected: VariantLogicalType,
    ) -> Result<Option<Vec<Option<VariantNested>>>> {
        let mut nested = Vec::with_capacity(items.len());
        for item in items {
            let Some((row, index)) = *item else {
                nested.push(None);
                continue;
            };
            let data = self.variant(row)?;
            let type_id = data.type_id(index)?;
            if type_id == expected {
                nested.push(Some(data.nested(index)?));
            } else if type_id == VariantLogicalType::VariantNull {
                nested.push(None);
            } else {
                self.error = format!(
                    "Expected to find VARIANT({}), found VARIANT({}) instead, can't convert",
                    expected.name(),
                    type_id.name()
                );
                return Ok(None);
            }
        }
        Ok(Some(nested))
    }

    /// The STRUCT or TUPLE of type `target` of each item that has `nested` data; `child` gives
    /// the item of field `index`, `None` if it is missing.
    fn convert_fields(
        &mut self,
        items: &[Item],
        nested: &[Option<VariantNested>],
        target: &LogicalType,
        child: impl Fn(&mut Self, u32, VariantNested, usize) -> Result<Option<u32>>,
    ) -> Result<Option<Vector>> {
        let fields = target.struct_children().unwrap_or_default();
        let mut columns = Vec::with_capacity(fields.len());
        for (index, (_, field_type)) in fields.iter().enumerate() {
            let mut children: Vec<Item> = Vec::with_capacity(items.len());
            for (item, nested) in items.iter().zip(nested) {
                let (Some((row, _)), Some(nested)) = (*item, *nested) else {
                    children.push(None);
                    continue;
                };
                let Some(value) = child(self, row, nested, index)? else {
                    return Ok(None);
                };
                children.push(Some((row, value)));
            }
            let (values, success) = self.cast(&children, field_type)?;
            if !success {
                return Ok(None);
            }
            columns.push(values);
        }
        let mut result = Vector::flat_with_children(target.clone(), columns, items.len().max(1));
        result.set_rows_null(&null_positions(nested));
        Ok(Some(result))
    }

    /// `ConvertVariantToStruct`; `None` if the items do not have the shape of `target`.
    fn convert_struct(&mut self, items: &[Item], target: &LogicalType) -> Result<Option<Vector>> {
        let Some(nested) = self.collect_nested(items, VariantLogicalType::Object)? else {
            return Ok(None);
        };
        let fields = target.struct_children().unwrap_or_default();
        self.convert_fields(items, &nested, target, |this, row, nested, index| {
            let name = &fields[index].0;
            let data = this.variant(row)?;
            let child = data.find_key(nested, name.as_bytes())?;
            if child.is_none() {
                // 2.0.1 `ConvertVariantToStruct` sorts the keys of the message.
                let mut keys = data.object_keys(nested)?;
                keys.sort_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
                this.error = format!(
                    "VARIANT(OBJECT({})) is missing key '{name}'",
                    ByteString::join(&keys, ",")
                );
            }
            Ok(child)
        })
    }

    /// `ConvertVariantToTuple`: a TUPLE reads an ARRAY positionally; `None` if the items do not
    /// have the shape of `target`.
    fn convert_tuple(&mut self, items: &[Item], target: &LogicalType) -> Result<Option<Vector>> {
        let Some(nested) = self.collect_nested(items, VariantLogicalType::Array)? else {
            return Ok(None);
        };
        self.convert_fields(items, &nested, target, |this, row, nested, index| {
            let child = this
                .variant(row)?
                .find_child(nested, &VariantPathComponent::Index(index as u32))?;
            if child.is_none() {
                this.error =
                    format!("VARIANT(ARRAY) is missing element at index {index}, can't convert to TUPLE");
            }
            Ok(child)
        })
    }

    /// The elements of the ARRAYs `nested`, one after the other, and those of each item;
    /// `size` NULLs for an item without an ARRAY.
    fn elements(
        &self,
        items: &[Item],
        nested: &[Option<VariantNested>],
        size: usize,
    ) -> Result<(Vec<Item>, Vec<ListEntry>)> {
        let mut elements: Vec<Item> = Vec::new();
        let mut entries = Vec::with_capacity(items.len());
        for (item, nested) in items.iter().zip(nested) {
            let start = elements.len();
            if let (Some((row, _)), Some(nested)) = (*item, *nested) {
                let data = self.variant(row)?;
                for index in 0..nested.child_count {
                    elements.push(Some((row, data.child(nested, index)?.values_index)));
                }
            } else {
                elements.resize(start + size, None);
            }
            entries.push(ListEntry::new(start, elements.len() - start));
        }
        Ok((elements, entries))
    }

    /// Converts the elements of the lists `entries` to `target`; `None` if a list does not
    /// convert.
    fn cast_elements(
        &mut self,
        elements: &[Item],
        entries: &[ListEntry],
        target: &LogicalType,
    ) -> Result<Option<Vector>> {
        if self.columnwise {
            let (values, success) = self.cast(elements, target)?;
            return Ok(success.then_some(values));
        }
        let mut values = Vector::flat(target.clone(), elements.len().max(1));
        for entry in entries {
            let range = entry.range();
            let (converted, success) = self.cast(&elements[range.clone()], target)?;
            if !success {
                return Ok(None);
            }
            copy_rows(&converted, 0, range.len(), &mut values, range.start)?;
        }
        Ok(Some(values))
    }

    /// `ConvertVariantToList` (also for MAP, whose entries are OBJECTs with `key` and
    /// `value` fields).
    fn convert_list(&mut self, items: &[Item], target: &LogicalType) -> Result<Option<Vector>> {
        let Some(nested) = self.collect_nested(items, VariantLogicalType::Array)? else {
            return Ok(None);
        };
        let (elements, entries) = self.elements(items, &nested, 0)?;
        let child_type = target
            .child_type()
            .ok_or_else(|| Error::internal("LIST type without an element type"))?;
        let Some(values) = self.cast_elements(&elements, &entries, child_type)? else {
            return Ok(None);
        };
        let mut result = Vector::flat_list(target.clone(), &entries, values, elements.len());
        result.set_rows_null(&null_positions(&nested));
        Ok(Some(result))
    }

    /// `ConvertVariantToArray`.
    fn convert_array(&mut self, items: &[Item], target: &LogicalType) -> Result<Option<Vector>> {
        let Some(nested) = self.collect_nested(items, VariantLogicalType::Array)? else {
            return Ok(None);
        };
        let (child_type, size) = target
            .array_child()
            .ok_or_else(|| Error::internal("ARRAY type without an element type"))?;
        let mut counts = nested.iter().flatten().map(|nested| nested.child_count);
        if let Some(found) = counts.find(|&count| u64::from(count) != u64::from(size)) {
            self.error = format!("Array size '{size}' was expected, found '{found}', can't convert VARIANT");
            return Ok(None);
        }
        let (elements, entries) = self.elements(items, &nested, size as usize)?;
        let Some(values) = self.cast_elements(&elements, &entries, child_type)? else {
            return Ok(None);
        };
        let mut result = Vector::flat_with_children(target.clone(), vec![values], items.len().max(1));
        result.set_rows_null(&null_positions(&nested));
        Ok(Some(result))
    }
}

/// The positions of the items that are `None`.
fn null_positions<T>(items: &[Option<T>]) -> Vec<usize> {
    (0..items.len())
        .filter(|&position| items[position].is_none())
        .collect()
}
