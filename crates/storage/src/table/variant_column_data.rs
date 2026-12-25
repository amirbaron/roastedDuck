//! VARIANT column storage (DuckDB's `VariantColumnData` with `variant_shredding.cpp` and
//! `variant_unshredding.cpp` of `storage/table/variant`, and the core `VariantShredding`
//! of `function/variant/variant_shredding.cpp`).
//!
//! Appends store a VARIANT column unshredded: a validity column and a STRUCT column with
//! the VARIANT layout ([`unshredded_type`]). A checkpoint of a large enough row group
//! shreds the column: the most common type of its values (and of the fields of OBJECTs
//! and the elements of ARRAYs, recursively) becomes a typed column, the "shredded" one,
//! which holds the values of that type; the other values stay in the unshredded column,
//! and the `untyped_value_index` of the shredded column points at them. Scans of a
//! shredded column put the values back together ([`from_shredded_columns`]).

mod shredded_vector;
pub use shredded_vector::{debug_shred, from_shredded_columns};

use std::collections::HashMap;

use roastedduck_common::libcxx::{UnorderedOrder, string_hash};
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_types::variant::{
    VariantAccess, VariantLogicalType as V, VariantPathComponent, unshredded_type,
};
use roastedduck_types::variant_normalizer::VariantNormalizer;
use roastedduck_types::variant_vector::{VariantRow, VariantVectorView};
use roastedduck_types::{
    ListEntry, LogicalType, LogicalTypeId, PhysicalType, StringHeap, StringT, ValidityMask, Vector,
};

use crate::statistics::{TYPED_VALUE_INDEX, UNTYPED_VALUE_INDEX};

/// The settings that decide the shredding of VARIANT columns at checkpoints.
#[derive(Clone, Debug, PartialEq)]
pub struct VariantShreddingConfig {
    /// `variant_minimum_shredding_size`: the rows a row group needs before its VARIANT
    /// columns are shredded; -1 disables shredding.
    pub minimum_size: i64,
    /// `force_variant_shredding`: the shredded type to use instead of the one the values
    /// suggest (`DBConfigOptions::force_variant_shredding` without its unshredded part).
    pub forced_type: Option<LogicalType>,
}

impl Default for VariantShreddingConfig {
    fn default() -> Self {
        Self {
            minimum_size: 30_000,
            forced_type: None,
        }
    }
}

impl VariantShreddingConfig {
    /// `EnableShredding`: whether a row group of `count` rows is shredded.
    pub(crate) fn enables_shredding(&self, count: u64) -> bool {
        self.minimum_size >= 0 && count >= self.minimum_size as u64
    }
}

/// The number of [`V`] tags (`VariantLogicalType::ENUM_SIZE`, `variant_shredding.hpp`).
const TYPE_COUNT: usize = V::ENUM_SIZE;

/// The type statistics of one position of the values (`VariantColumnStatsData`): the root,
/// a field of OBJECTs or the elements of ARRAYs.
#[derive(Debug)]
struct ColumnStats {
    /// How often each type occurs.
    type_counts: [u64; TYPE_COUNT],
    decimal_width: u32,
    decimal_scale: u32,
    /// Whether every DECIMAL has the same width and scale.
    decimal_consistent: bool,
    total_count: u64,
    /// The fields (name and column index) in the iteration order of the
    /// `unordered_map<string, idx_t>` DuckDB keeps them in, which orders shredded fields.
    fields: UnorderedOrder<(ByteString, usize)>,
    /// The column of each field by name.
    field_columns: HashMap<ByteString, usize>,
    element: Option<usize>,
}

impl Default for ColumnStats {
    fn default() -> Self {
        Self {
            type_counts: [0; TYPE_COUNT],
            decimal_width: 0,
            decimal_scale: 0,
            decimal_consistent: false,
            total_count: 0,
            fields: UnorderedOrder::default(),
            field_columns: HashMap::new(),
            element: None,
        }
    }
}

/// The type analysis of the values of a VARIANT column (`VariantShreddingStats`).
#[derive(Debug)]
pub(crate) struct ShreddingAnalysis {
    /// The root first, then the fields and elements as they are found.
    columns: Vec<ColumnStats>,
}

impl ShreddingAnalysis {
    pub(crate) fn new() -> Self {
        Self {
            columns: vec![ColumnStats::default()],
        }
    }

    /// `VariantShreddingStats::Update` for one non-NULL value (NULL rows are not counted).
    pub(crate) fn update(&mut self, data: &VariantRow) -> Result<()> {
        self.visit(data, 0, 0)
    }

    /// `VariantStatsVisitor`: counts the type of value `value_index` at `column`.
    fn visit(&mut self, data: &VariantRow, value_index: u32, column: usize) -> Result<()> {
        let type_id = data.type_id(value_index)?;
        let stats = &mut self.columns[column];
        stats.type_counts[type_id as usize] += 1;
        stats.total_count += 1;
        match type_id {
            V::Decimal => {
                let (width, scale, _) = data.decimal(value_index)?;
                if stats.type_counts[V::Decimal as usize] == 1 {
                    stats.decimal_width = width;
                    stats.decimal_scale = scale;
                    stats.decimal_consistent = true;
                } else if stats.decimal_consistent
                    && (width != stats.decimal_width || scale != stats.decimal_scale)
                {
                    stats.decimal_consistent = false;
                }
            }
            V::Array => {
                let element = self.element(column);
                let nested = data.nested(value_index)?;
                for index in 0..nested.child_count {
                    self.visit(data, data.child(nested, index)?.values_index, element)?;
                }
            }
            V::Object => {
                let nested = data.nested(value_index)?;
                for index in 0..nested.child_count {
                    let child = data.child(nested, index)?;
                    let field = self.field(column, data.child_key(child)?);
                    self.visit(data, child.values_index, field)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// `GetOrCreateElement`.
    fn element(&mut self, parent: usize) -> usize {
        if let Some(element) = self.columns[parent].element {
            return element;
        }
        let element = self.columns.len();
        self.columns[parent].element = Some(element);
        self.columns.push(ColumnStats::default());
        element
    }

    /// `GetOrCreateField`.
    fn field(&mut self, parent: usize, name: &[u8]) -> usize {
        if let Some(&column) = self.columns[parent].field_columns.get(name) {
            return column;
        }
        let column = self.columns.len();
        let parent_stats = &mut self.columns[parent];
        let key = ByteString::from(name);
        parent_stats.field_columns.insert(key.clone(), column);
        parent_stats
            .fields
            .insert(string_hash(name), (key, column), |a, b| a.0 == b.0);
        self.columns.push(ColumnStats::default());
        column
    }

    /// `VariantShreddingStats::GetShreddedType`: the type to shred the values on, if the
    /// values suggest any.
    pub(crate) fn shredded_type(&self) -> Result<Option<LogicalType>> {
        self.shredded_type_of(0, None, false)
    }

    /// `GetShreddedTypeInternal`: the shredded type of `column`, whose parent OBJECTs number
    /// `parent_count`.
    fn shredded_type_of(
        &self,
        column: usize,
        parent_count: Option<u64>,
        force_partial: bool,
    ) -> Result<Option<LogicalType>> {
        let stats = &self.columns[column];
        if parent_count.is_some_and(|parent_count| stats.total_count > parent_count) {
            return Err(Error::internal(
                "Column count is larger than parent count - this should not be possible",
            ));
        }
        let total_value_count = parent_count.unwrap_or(stats.total_count);
        let null_count = stats.type_counts[V::VariantNull as usize];
        if null_count == stats.total_count {
            // All NULL: shred on INTEGER.
            return Ok(Some(wrap_shredded(
                LogicalType::INTEGER,
                !force_partial && null_count == total_value_count,
            )));
        }
        let mut max_count = 0;
        let mut type_index = 0;
        // VARIANT_NULL cannot be shredded on.
        for index in 1..TYPE_COUNT {
            if index == V::Decimal as usize && !stats.decimal_consistent {
                continue;
            }
            let count = stats.type_counts[index] + null_count;
            if max_count == 0 || count > max_count {
                max_count = count;
                type_index = index;
            }
        }
        if max_count == 0 {
            return Ok(None);
        }
        let fully_consistent = !force_partial && max_count == total_value_count;
        let type_id = V::from_u8(type_index as u8)?;
        let typed = match type_id {
            V::Object => {
                let mut fields = Vec::new();
                let mut names = std::collections::HashSet::new();
                for position in stats.fields.order() {
                    let (name, field_column) = &stats.fields.keys()[position];
                    // Empty field names are not shredded.
                    if name.is_empty() {
                        continue;
                    }
                    // STRUCT field names ignore case, the keys of a VARIANT object do not.
                    if !names.insert(name.as_bytes().to_ascii_lowercase()) {
                        return Ok(None);
                    }
                    if let Some(field_type) =
                        self.shredded_type_of(*field_column, Some(total_value_count), force_partial)?
                    {
                        fields.push((name.clone(), field_type));
                    }
                }
                if fields.is_empty() {
                    return Ok(None);
                }
                // OBJECTs are never fully consistent.
                return Ok(Some(wrap_shredded(LogicalType::struct_type(fields), false)));
            }
            V::Array => {
                let element = stats
                    .element
                    .ok_or_else(|| Error::internal("ARRAY values without element statistics"))?;
                let Some(element_type) = self.shredded_type_of(element, None, force_partial)? else {
                    return Ok(None);
                };
                LogicalType::list(element_type)
            }
            V::Decimal => LogicalType::decimal(stats.decimal_width as u8, stats.decimal_scale as u8),
            other => produce_shredded_type(other)?,
        };
        Ok(Some(wrap_shredded(typed, fully_consistent)))
    }
}

/// `ProduceShreddedType`: the DuckDB type of a primitive VARIANT type.
fn produce_shredded_type(type_id: V) -> Result<LogicalType> {
    Ok(match type_id {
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
        V::Varchar => LogicalType::VARCHAR,
        V::Blob => LogicalType::BLOB,
        V::Uuid => LogicalType::UUID,
        V::Date => LogicalType::DATE,
        V::TimeMicros => LogicalType::TIME,
        V::TimeNanos => LogicalType::simple(LogicalTypeId::TimeNs),
        V::TimestampSec => LogicalType::simple(LogicalTypeId::TimestampSec),
        V::TimestampMilis => LogicalType::simple(LogicalTypeId::TimestampMs),
        V::TimestampMicros => LogicalType::TIMESTAMP,
        V::TimestampNanos => LogicalType::TIMESTAMP_NS,
        V::TimeMicrosTz => LogicalType::simple(LogicalTypeId::TimeTz),
        V::TimestampMicrosTz => LogicalType::TIMESTAMP_TZ,
        V::TimestampNanosTz => LogicalType::TIMESTAMP_TZ_NS,
        V::Interval => LogicalType::INTERVAL,
        V::Bignum => LogicalType::BIGNUM,
        V::Bitstring => LogicalType::BIT,
        V::Geometry => LogicalType::GEOMETRY,
        V::Decimal => return Err(Error::internal("Can't shred on DECIMAL")),
        V::Object | V::Array => return Err(Error::internal("Already handled above")),
        V::VariantNull => {
            return Err(Error::not_implemented(format!(
                "Shredding on VariantLogicalType::{} not supported yet",
                type_id.name()
            )));
        }
    })
}

/// `SetShreddedType`: a fully consistent primitive level is the typed type itself; other
/// levels are `STRUCT(typed_value, [untyped_value_index])`.
fn wrap_shredded(typed: LogicalType, fully_consistent: bool) -> LogicalType {
    if fully_consistent && !typed.is_nested() {
        return typed;
    }
    let mut fields = vec![("typed_value".into(), typed)];
    if !fully_consistent {
        fields.push(("untyped_value_index".into(), LogicalType::UINTEGER));
    }
    LogicalType::struct_type(fields)
}

/// `GetVariantType`: the VARIANT types stored in a typed column of type `ty`.
fn variant_types(ty: &LogicalType) -> Result<&'static [V]> {
    use LogicalTypeId as L;
    Ok(match ty.id() {
        L::Any => &[],
        L::Struct => &[V::Object],
        L::List => &[V::Array],
        L::Boolean => &[V::BoolTrue, V::BoolFalse],
        L::TinyInt => &[V::Int8],
        L::SmallInt => &[V::Int16],
        L::Integer => &[V::Int32],
        L::BigInt => &[V::Int64],
        L::HugeInt => &[V::Int128],
        L::UTinyInt => &[V::Uint8],
        L::USmallInt => &[V::Uint16],
        L::UInteger => &[V::Uint32],
        L::UBigInt => &[V::Uint64],
        L::UHugeInt => &[V::Uint128],
        L::Float => &[V::Float],
        L::Double => &[V::Double],
        L::Decimal => &[V::Decimal],
        L::Date => &[V::Date],
        L::Time => &[V::TimeMicros],
        L::TimeTz => &[V::TimeMicrosTz],
        L::TimestampTz => &[V::TimestampMicrosTz],
        L::TimestampTzNs => &[V::TimestampNanosTz],
        L::Timestamp => &[V::TimestampMicros],
        L::TimestampSec => &[V::TimestampSec],
        L::TimestampMs => &[V::TimestampMilis],
        L::TimestampNs => &[V::TimestampNanos],
        L::Blob => &[V::Blob],
        L::Varchar => &[V::Varchar],
        L::Uuid => &[V::Uuid],
        L::Bignum => &[V::Bignum],
        L::TimeNs => &[V::TimeNanos],
        L::Interval => &[V::Interval],
        L::Bit => &[V::Bitstring],
        L::Geometry => &[V::Geometry],
        _ => {
            return Err(Error::binder(format!(
                "Type '{ty}' can't be translated to a VARIANT type"
            )));
        }
    })
}

/// A value to write: its row, its index in the row's `values` and the row of the result
/// vector it goes to (the `sel`, `value_index_sel` and `result_sel` of DuckDB).
#[derive(Clone, Copy, Debug)]
struct Item {
    row: usize,
    value_index: u32,
    result: usize,
}

/// A flat vector of the shredded result under construction.
#[derive(Debug)]
struct OutVector {
    ty: LogicalType,
    count: usize,
    validity: ValidityMask,
    data: OutData,
}

#[derive(Debug)]
enum OutData {
    /// The slots of a fixed-size type, each of `width` bytes.
    Fixed { width: usize, slots: Vec<u8> },
    Strings {
        slots: Vec<StringT>,
        heap: StringHeap,
    },
    /// The vectors of the fields.
    Struct(Vec<usize>),
    /// The elements of each row and their vector.
    List {
        entries: Vec<ListEntry>,
        child: usize,
    },
}

/// A value that stays unshredded: where it is in its row, where its index in the
/// unshredded VARIANT goes, and for a partially shredded OBJECT the positions of the
/// fields that are not shredded (`UnshreddedValue`).
#[derive(Debug)]
struct UnshreddedValue {
    source_value_index: u32,
    /// The vector and row of its `untyped_value_index`.
    target: (usize, usize),
    unshredded_children: Vec<u32>,
}

/// `DuckDBVariantShredding`: writes VARIANT values into a shredded vector, column by
/// column like DuckDB, which decides the order of the unshredded values of a row.
struct Shredder<'a> {
    rows: Vec<Option<VariantRow<'a>>>,
    /// The vectors of the result.
    vectors: Vec<OutVector>,
    /// Per row, the values that stay unshredded.
    unshredded_values: Vec<Vec<UnshreddedValue>>,
}

impl<'a> Shredder<'a> {
    fn new(rows: Vec<Option<VariantRow<'a>>>) -> Self {
        Self {
            unshredded_values: (0..rows.len()).map(|_| Vec::new()).collect(),
            rows,
            vectors: Vec::new(),
        }
    }

    /// Allocates a (valid) vector of `ty` with `count` rows, and its children.
    fn allocate(&mut self, ty: &LogicalType, count: usize) -> usize {
        let data = match ty.physical_type() {
            PhysicalType::Struct => OutData::Struct(
                ty.struct_children()
                    .unwrap_or_default()
                    .iter()
                    .map(|(_, field)| self.allocate(field, count))
                    .collect(),
            ),
            PhysicalType::List => OutData::List {
                entries: vec![ListEntry::default(); count],
                child: self.allocate(ty.child_type().unwrap_or(&LogicalType::INVALID), 0),
            },
            PhysicalType::Varchar => OutData::Strings {
                slots: vec![StringT::default(); count],
                heap: StringHeap::default(),
            },
            physical => {
                let width = physical.size();
                OutData::Fixed {
                    width,
                    slots: vec![0; count * width],
                }
            }
        };
        self.vectors.push(OutVector {
            ty: ty.clone(),
            count,
            validity: ValidityMask::all_valid(),
            data,
        });
        self.vectors.len() - 1
    }

    /// Makes the elements `vector` of a list, which have no rows yet, `count` rows long
    /// (`ListVector::Reserve`).
    fn resize(&mut self, vector: usize, count: usize) {
        let target = &mut self.vectors[vector];
        target.count = count;
        match &mut target.data {
            OutData::Fixed { width, slots } => slots.resize(count * *width, 0),
            OutData::Strings { slots, .. } => slots.resize(count, StringT::default()),
            OutData::List { entries, .. } => entries.resize(count, ListEntry::default()),
            OutData::Struct(fields) => {
                for field in fields.clone() {
                    self.resize(field, count);
                }
            }
        }
    }

    fn fields(&self, vector: usize) -> &[usize] {
        match &self.vectors[vector].data {
            OutData::Struct(fields) => fields,
            _ => &[],
        }
    }

    /// `FlatVector::SetNull`: a NULL STRUCT has NULL fields.
    fn set_null(&mut self, vector: usize, row: usize) {
        let target = &mut self.vectors[vector];
        target.validity.set_invalid(row, target.count);
        for index in 0..self.fields(vector).len() {
            self.set_null(self.fields(vector)[index], row);
        }
    }

    /// Writes the index of an unshredded value (0 for a missing field) to an
    /// `untyped_value_index` vector.
    fn set_untyped_index(&mut self, vector: usize, row: usize, index: u32) -> Result<()> {
        let OutData::Fixed { width: 4, slots } = &mut self.vectors[vector].data else {
            return Err(Error::internal("an untyped_value_index that is no UINTEGER"));
        };
        slots[row * 4..][..4].copy_from_slice(&index.to_ne_bytes());
        Ok(())
    }

    /// The typed and untyped vectors of a shredded level: `STRUCT(typed_value,
    /// [untyped_value_index])`, or a primitive vector of typed values.
    fn split_level(&self, vector: usize) -> (usize, Option<usize>) {
        if self.vectors[vector].ty.id() != LogicalTypeId::Struct {
            return (vector, None);
        }
        let fields = self.fields(vector);
        (
            fields[TYPED_VALUE_INDEX],
            fields.get(UNTYPED_VALUE_INDEX).copied(),
        )
    }

    fn row(&self, row: usize) -> Result<VariantRow<'a>> {
        self.rows[row].ok_or_else(|| Error::internal("shredding a NULL VARIANT value"))
    }

    /// `DuckDBVariantShredding::WriteVariantValues`: writes `items` into the shredded
    /// level `result`, noting the values that stay unshredded.
    fn write_variant_values(&mut self, result: usize, items: &[Item]) -> Result<()> {
        let (typed, untyped) = self.split_level(result);
        let typed_type = self.vectors[typed].ty.clone();
        let types = variant_types(&typed_type)?;
        // `AnalyzeVariantValues`.
        let mut shredded = Vec::with_capacity(items.len());
        for &item in items {
            // NULL rows and VARIANT NULLs have a NULL `untyped_value_index`.
            let mut unshredded = None;
            let mut is_shredded = false;
            if let Some(data) = &self.rows[item.row] {
                if value_is_shredded(data, item.value_index, &typed_type, types)? {
                    is_shredded = true;
                    if typed_type.id() == LogicalTypeId::Struct {
                        // The fields an OBJECT is not shredded on stay unshredded.
                        let children = unshredded_object_children(data, item.value_index, &typed_type)?;
                        unshredded = (!children.is_empty()).then_some(children);
                    }
                } else if data.type_id(item.value_index)? != V::VariantNull {
                    unshredded = Some(Vec::new());
                }
            }
            if let Some(unshredded_children) = unshredded {
                let untyped = untyped.ok_or_else(inconsistent_values)?;
                self.unshredded_values[item.row].push(UnshreddedValue {
                    source_value_index: item.value_index,
                    target: (untyped, item.result),
                    unshredded_children,
                });
            } else if let Some(untyped) = untyped {
                self.set_null(untyped, item.result);
            }
            if is_shredded {
                shredded.push(item);
            } else {
                self.set_null(typed, item.result);
            }
        }
        if !shredded.is_empty() {
            self.write_typed_values(typed, &shredded)?;
        }
        Ok(())
    }

    /// `VariantShredding::WriteTypedValues`.
    fn write_typed_values(&mut self, typed: usize, items: &[Item]) -> Result<()> {
        match self.vectors[typed].data {
            OutData::Struct(_) => self.write_typed_object_values(typed, items),
            OutData::List { .. } => self.write_typed_array_values(typed, items),
            _ => self.write_typed_primitive_values(typed, items),
        }
    }

    /// `WriteTypedPrimitiveValues`: the payload of each value as the typed type (decimals
    /// keep their unscaled value).
    fn write_typed_primitive_values(&mut self, typed: usize, items: &[Item]) -> Result<()> {
        let rows = &self.rows;
        let row = |item: &Item| {
            rows[item.row]
                .as_ref()
                .ok_or_else(|| Error::internal("shredding a NULL VARIANT value"))
        };
        match &mut self.vectors[typed].data {
            OutData::Strings { slots, heap } => {
                for item in items {
                    slots[item.result] = heap.add(row(item)?.string(item.value_index)?);
                }
            }
            OutData::Fixed { width, slots } => {
                let width = *width;
                for item in items {
                    let data = row(item)?;
                    let slot = &mut slots[item.result * width..][..width];
                    match data.type_id(item.value_index)? {
                        V::BoolTrue => slot.fill(1),
                        V::BoolFalse => slot.fill(0),
                        // The payload of a DECIMAL ends with the value; the others are the value.
                        _ => {
                            let payload = data.raw_payload(item.value_index)?;
                            let value = payload
                                .len()
                                .checked_sub(width)
                                .and_then(|start| payload.get(start..))
                                .ok_or_else(|| Error::internal("VARIANT data too short"))?;
                            slot.copy_from_slice(value);
                        }
                    }
                }
            }
            _ => return Err(Error::internal("writing a primitive value to a nested vector")),
        }
        Ok(())
    }

    /// `WriteTypedObjectValues`: each shredded field of the OBJECTs, by exact name; a
    /// missing field has a NULL typed value and an `untyped_value_index` of 0.
    fn write_typed_object_values(&mut self, typed: usize, items: &[Item]) -> Result<()> {
        let object_type = self.vectors[typed].ty.clone();
        let names = object_type.struct_children().unwrap_or_default();
        let nested = items
            .iter()
            .map(|item| self.row(item.row)?.nested(item.value_index))
            .collect::<Result<Vec<_>>>()?;
        let mut present = Vec::with_capacity(items.len());
        for (index, (name, _)) in names.iter().enumerate() {
            let field = self.fields(typed)[index];
            let (field_typed, field_untyped) = self.split_level(field);
            present.clear();
            for (item, nested) in items.iter().zip(&nested) {
                if let Some(value_index) = self.row(item.row)?.find_key(*nested, name.as_bytes())? {
                    present.push(Item { value_index, ..*item });
                    continue;
                }
                self.set_null(field_typed, item.result);
                let untyped = field_untyped.ok_or_else(|| {
                    Error::internal("Field is missing but untyped_value_index is not set")
                })?;
                self.set_untyped_index(untyped, item.result, 0)?;
            }
            if !present.is_empty() {
                self.write_variant_values(field, &present)?;
            }
        }
        Ok(())
    }

    /// `WriteTypedArrayValues`: the elements of all ARRAYs go to the list's child vector.
    fn write_typed_array_values(&mut self, typed: usize, items: &[Item]) -> Result<()> {
        let mut children = Vec::with_capacity(items.len());
        let mut lengths = Vec::with_capacity(items.len());
        for item in items {
            let data = self.row(item.row)?;
            let nested = data.nested(item.value_index)?;
            lengths.push(ListEntry::new(children.len(), nested.child_count as usize));
            for index in 0..nested.child_count {
                children.push(Item {
                    row: item.row,
                    value_index: data.child(nested, index)?.values_index,
                    result: children.len(),
                });
            }
        }
        let OutData::List { entries, child } = &mut self.vectors[typed].data else {
            return Err(Error::internal("writing ARRAY values to a non-list vector"));
        };
        for (item, length) in items.iter().zip(lengths) {
            entries[item.result] = length;
        }
        let child = *child;
        self.resize(child, children.len());
        self.write_variant_values(child, &children)
    }

    /// Takes vector `vector` out as a flat vector.
    fn take_vector(&mut self, vector: usize) -> Vector {
        let target = &mut self.vectors[vector];
        let (ty, count) = (target.ty.clone(), target.count);
        let validity = std::mem::take(&mut target.validity);
        let mut result = match std::mem::replace(&mut target.data, OutData::Struct(Vec::new())) {
            OutData::Fixed { slots, .. } => {
                let mut result = Vector::flat_for_overwrite(ty, count.max(1));
                result.data_bytes_mut()[..slots.len()].copy_from_slice(&slots);
                result
            }
            OutData::Strings { slots, heap } => {
                let mut result = Vector::flat_from_slice(ty, &slots);
                result.add_heap(heap);
                result
            }
            OutData::Struct(fields) => {
                let fields = fields
                    .into_iter()
                    .map(|field| self.take_vector(field))
                    .collect();
                Vector::flat_with_children(ty, fields, count.max(1))
            }
            OutData::List { entries, child } => {
                let length = self.vectors[child].count;
                Vector::flat_list(ty, &entries, self.take_vector(child), length)
            }
        };
        result.set_validity(validity);
        result
    }
}

fn inconsistent_values() -> Error {
    Error::invalid_input(
        "Failed to shred variant value - untyped_value was not set but inconsistent values were found",
    )
}

/// `VariantShreddingState::ValueIsShredded`: whether value `value_index` has a type of the
/// typed column (a DECIMAL also needs its physical type).
fn value_is_shredded(
    data: &VariantRow,
    value_index: u32,
    typed_type: &LogicalType,
    types: &[V],
) -> Result<bool> {
    let type_id = data.type_id(value_index)?;
    if !types.contains(&type_id) {
        return Ok(false);
    }
    if type_id == V::Decimal {
        let (width, _, _) = data.decimal(value_index)?;
        let physical = match width {
            0..=4 => PhysicalType::Int16,
            5..=9 => PhysicalType::Int32,
            10..=18 => PhysicalType::Int64,
            _ => PhysicalType::Int128,
        };
        return Ok(physical == typed_type.physical_type());
    }
    Ok(true)
}

/// `UnshreddedObjectChildren`: the positions of the fields of an OBJECT that the shredded
/// STRUCT `typed_type` has no field for. VARIANT keys are case-sensitive.
fn unshredded_object_children(
    data: &VariantRow,
    value_index: u32,
    typed_type: &LogicalType,
) -> Result<Vec<u32>> {
    let shredded_fields = typed_type.struct_children().unwrap_or_default();
    let nested = data.nested(value_index)?;
    let mut result = Vec::new();
    for index in 0..nested.child_count {
        let key = data.child_key(data.child(nested, index)?)?;
        if !shredded_fields
            .iter()
            .any(|(name, _)| name.as_bytes() == key)
        {
            result.push(index);
        }
    }
    Ok(result)
}

/// `VariantColumnData::ShredVariantData`: the unshredded and the shredded (of
/// `shredded_type`) vector of the first `count` rows of a VARIANT vector.
pub(crate) fn shred_rows(
    input: &Vector,
    count: usize,
    shredded_type: &LogicalType,
) -> Result<(Vector, Vector)> {
    let view = VariantVectorView::new(input)?;
    let mut shredder = Shredder::new((0..count).map(|row| view.row(row)).collect());
    let shredded = shredder.allocate(shredded_type, count);
    let items: Vec<Item> = (0..count)
        .map(|row| Item {
            row,
            value_index: 0,
            result: row,
        })
        .collect();
    shredder.write_variant_values(shredded, &items)?;
    // Now the unshredded values: each row's in one VARIANT, in the order they were found.
    let mut unshredded = VariantNormalizer::with_capacity(count);
    for row in 0..count {
        let values = std::mem::take(&mut shredder.unshredded_values[row]);
        if values.is_empty() {
            unshredded.push_null();
            continue;
        }
        let data = shredder.row(row)?;
        unshredded.start_row();
        for value in values {
            let index = unshredded
                .value_count()?
                .checked_add(1)
                .ok_or_else(|| Error::internal("VARIANT exceeds 4 GiB"))?;
            let (vector, result) = value.target;
            shredder.set_untyped_index(vector, result, index)?;
            if value.unshredded_children.is_empty() {
                unshredded.visit(&data, value.source_value_index)?;
            } else {
                unshredded.visit_object_fields(
                    &data,
                    value.source_value_index,
                    &value.unshredded_children,
                )?;
            }
        }
    }
    Ok((
        unshredded.finish(&unshredded_type()),
        shredder.take_vector(shredded),
    ))
}

/// Whether the values of a shredded primitive field of type `ty` can be read back as
/// VARIANTs by [`encode_vector`].
pub(crate) fn reads_as_variant(ty: &LogicalType) -> bool {
    V::of_scalar(ty).is_some() && ty.alias().is_none()
}

/// `VariantUtils::VariantExtract` along a path of OBJECT fields: each row's value rooted
/// at the field; NULL where a level is not an OBJECT, lacks the field, or the field is a
/// VARIANT NULL.
pub(crate) fn extract_path<S: AsRef<[u8]>>(input: &Vector, path: &[S], count: usize) -> Result<Vector> {
    let components: Vec<VariantPathComponent> = path
        .iter()
        .map(|key| VariantPathComponent::Key(ByteString::from(key.as_ref())))
        .collect();
    roastedduck_types::variant_vector::extract(input, &components, count)
}

#[cfg(test)]
mod tests {
    use roastedduck_types::Value;
    use roastedduck_types::variant::{VariantData, encode_value, encode_vector};

    use super::*;

    fn variant(value: &Value) -> Option<VariantData> {
        encode_value(value)
            .unwrap()
            .map(|encoded| VariantData::from_value(&encoded).unwrap().unwrap())
    }

    fn variants(rows: &[Option<VariantData>]) -> Vector {
        VariantData::write_vector(rows, &LogicalType::variant())
    }

    fn rows_of(vector: &Vector, count: usize) -> Vec<Option<VariantData>> {
        (0..count)
            .map(|row| VariantData::from_vector(vector, row).unwrap())
            .collect()
    }

    /// Shreds `rows` on the type their analysis suggests and unshreds them again.
    fn roundtrip(rows: &[Option<VariantData>]) -> (LogicalType, Vec<Option<VariantData>>) {
        let input = variants(rows);
        let view = VariantVectorView::new(&input).unwrap();
        let mut analysis = ShreddingAnalysis::new();
        for row in (0..rows.len()).filter_map(|row| view.row(row)) {
            analysis.update(&row).unwrap();
        }
        let shredded_type = analysis.shredded_type().unwrap().unwrap();
        let values = roundtrip_on(rows, &shredded_type);
        (shredded_type, values)
    }

    /// Shreds `rows` on `shredded_type` and unshreds them again.
    fn roundtrip_on(rows: &[Option<VariantData>], shredded_type: &LogicalType) -> Vec<Option<VariantData>> {
        let (unshredded, shredded) = shred_rows(&variants(rows), rows.len(), shredded_type).unwrap();
        let result = from_shredded_columns(unshredded, shredded, rows.len()).unwrap();
        rows_of(&result, rows.len())
    }

    /// `rows` in canonical form, which is what unshredding gives.
    fn normalized(rows: &[Option<VariantData>]) -> Vec<Option<VariantData>> {
        let mut normalizer = VariantNormalizer::with_capacity(rows.len());
        for row in rows {
            match row {
                Some(row) => {
                    normalizer.start_row();
                    normalizer.visit(row, 0).unwrap();
                }
                None => normalizer.push_null(),
            }
        }
        rows_of(&normalizer.finish(&LogicalType::variant()), rows.len())
    }

    fn object(fields: Vec<(&str, Value)>) -> Value {
        Value::struct_value(
            fields
                .into_iter()
                .map(|(name, value)| (ByteString::from(name), value))
                .collect(),
        )
    }

    #[test]
    fn sliced_shredded_vectors_keep_overlay_indices_and_detach_on_write() -> Result<()> {
        use roastedduck_types::{SelectionVector, VectorKind};

        let rows = [
            variant(&object(vec![("a", Value::integer(7))])),
            variant(&object(vec![("a", Value::varchar("text")), ("A", Value::integer(9))])),
            None,
            variant(&object(vec![("b", Value::integer(4))])),
        ];
        let mut input = variants(&rows);
        debug_shred(&mut input, rows.len())?;
        let mut selected = input.slice(&SelectionVector::new(vec![1, 0, 2, 3, 1]));
        assert_eq!(selected.kind(), VectorKind::Shredded);
        let lower = extract_path(&selected, &["a"], 5)?;
        let upper = extract_path(&selected, &["A"], 5)?;
        assert_eq!(lower.get_value(0).to_varchar()?, "text");
        assert_eq!(lower.get_value(1).to_varchar()?, "7");
        assert!(lower.is_null(2) && lower.is_null(3) && upper.is_null(1));
        assert_eq!(upper.get_value(4).to_varchar()?, "9");
        let original = selected.get_value(0);
        selected.set_null(0);
        assert_eq!(selected.kind(), VectorKind::Flat);
        assert!(selected.is_null(0));
        assert_eq!(selected.get_value(4), original);
        assert_eq!(input.get_value(1), original);
        assert_eq!(input.kind(), VectorKind::Shredded);
        Ok(())
    }

    #[test]
    fn shredding_roundtrips_mixed_values() {
        let rows = vec![
            variant(&object(vec![
                ("a", Value::integer(1)),
                ("b", Value::varchar("x")),
            ])),
            variant(&object(vec![
                ("a", Value::varchar("not an int")),
                ("c", Value::boolean(true)),
            ])),
            None,
            variant(&Value::integer(42)),
            variant(&object(vec![
                ("a", Value::integer(2)),
                ("b", Value::varchar("y")),
            ])),
            variant(&Value::list(
                LogicalType::INTEGER,
                vec![Value::integer(1), Value::null(LogicalType::INTEGER)],
            )),
        ];
        let (shredded_type, values) = roundtrip(&rows);
        // The fields come in the order of DuckDB's `unordered_map` (checked against DuckDB).
        assert_eq!(
            shredded_type.to_string(),
            "STRUCT(typed_value STRUCT(b STRUCT(typed_value VARCHAR, untyped_value_index UINTEGER), \
             c STRUCT(typed_value BOOLEAN, untyped_value_index UINTEGER), \
             a STRUCT(typed_value INTEGER, untyped_value_index UINTEGER)), untyped_value_index UINTEGER)"
        );
        assert_eq!(values, normalized(&rows));
    }

    #[test]
    fn objects_without_shredded_fields_keep_their_fields() {
        // {'b': 1} shredded on STRUCT(a INTEGER) has unshredded fields only, and {} has no
        // fields at all: 2.0.1's `VariantIterator` reads them back as they were (a shredded
        // OBJECT is never missing).
        let rows = vec![
            variant(&object(vec![("a", Value::integer(2))])),
            variant(&object(vec![("b", Value::integer(1))])),
            variant(&object(vec![])),
            variant(&object(vec![("a", Value::null(LogicalType::INTEGER))])),
        ];
        let shredding = crate::statistics::wrap_shredded_levels(&LogicalType::struct_type(vec![(
            "a".into(),
            LogicalType::INTEGER,
        )]));
        let values = roundtrip_on(&rows, &shredding);
        assert_eq!(values, normalized(&rows));
    }

    #[test]
    fn timestamptz_ns_values_shred_on_timestamptz_ns() {
        // The last tag (2.0.1's TIMESTAMP_NANOS_TZ) is counted like every other one; the type
        // table used to end one tag short (review M4 part 2, B1).
        assert_eq!(TYPE_COUNT, V::TimestampNanosTz as usize + 1);
        let rows: Vec<_> = (0..4)
            .map(|nanos| variant(&Value::timestamp_tz_ns(1_700_000_000_000_000_007 + nanos)))
            .collect();
        let (shredded_type, values) = roundtrip(&rows);
        assert_eq!(shredded_type, LogicalType::TIMESTAMP_TZ_NS);
        assert_eq!(values, rows);
    }

    #[test]
    fn shredded_primitives_read_as_the_variants_they_were() {
        // An extract pushed into a fully shredded field reads its values as VARIANTs without
        // unshredding: each must be the VARIANT the value was, and a NULL SQL NULL.
        use roastedduck_types::{Date, Timestamp, Uuid};
        let columns: Vec<Vec<Value>> = vec![
            vec![Value::boolean(true), Value::boolean(false)],
            vec![Value::tinyint(-3), Value::tinyint(i8::MAX)],
            vec![Value::integer(7), Value::integer(i32::MIN)],
            vec![Value::bigint(-1), Value::bigint(i64::MAX)],
            vec![Value::hugeint(i128::MIN + 1), Value::hugeint(12)],
            vec![Value::ubigint(u64::MAX), Value::ubigint(0)],
            vec![Value::float(1.5), Value::float(-0.0)],
            vec![Value::double(2.25), Value::double(f64::INFINITY)],
            vec![Value::date(Date(19_000)), Value::date(Date(-1))],
            vec![
                Value::timestamp(Timestamp(1_700_000_000_123_456)),
                Value::timestamp(Timestamp(-7)),
            ],
            vec![
                Value::timestamp_ns(1_700_000_000_123_456_789),
                Value::timestamp_ns(-7),
            ],
            vec![
                Value::timestamp_tz(Timestamp(1_700_000_000_123_456)),
                Value::timestamp_tz(Timestamp(3)),
            ],
            vec![
                Value::timestamp_tz_ns(1_700_000_000_123_456_789),
                Value::timestamp_tz_ns(3),
            ],
            vec![Value::decimal(-123, 4, 1), Value::decimal(999, 4, 1)],
            vec![Value::decimal(123_456_789_012, 18, 3), Value::decimal(-1, 18, 3)],
            vec![
                Value::decimal(-(10_i128.pow(37)), 38, 2),
                Value::decimal(5, 38, 2),
            ],
            vec![
                Value::varchar("short"),
                Value::varchar("a string longer than twelve bytes"),
            ],
            vec![Value::blob(b"\x00\xff"), Value::blob(&[7; 40])],
            vec![Value::uuid(Uuid(1)), Value::uuid(Uuid(i128::MIN))],
        ];
        for values in columns {
            let ty = values[0].logical_type().clone();
            let mut vector = Vector::flat(ty.clone(), values.len() + 1);
            for (row, value) in values.iter().enumerate() {
                vector.set_value(row, value).unwrap();
            }
            vector.set_null(values.len());
            assert!(reads_as_variant(&ty), "{ty}");
            let result = encode_vector(&vector, values.len() + 1).unwrap();
            for (row, value) in values.iter().enumerate() {
                let expected = variant(value);
                assert_eq!(
                    VariantData::from_vector(&result, row).unwrap(),
                    expected,
                    "{ty} row {row}"
                );
            }
            assert!(result.is_null(values.len()), "{ty}");
        }
        // A type a shredded field is not read back from directly.
        assert!(!reads_as_variant(&LogicalType::VARCHAR.with_alias("JSON")));
    }
}
