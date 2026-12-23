//! Column statistics (DuckDB's `storage/statistics`): NULL-ness, numeric min/max, string
//! prefixes and nested children. Segments keep them as zone maps for filter pruning; the
//! optimizer reads them through `DataTable::column_statistics`.

mod derived;
mod distinct;
mod geometry;
mod numeric;
mod serialize;
mod string;
mod variant;
mod verify;

pub use derived::{temporal_infinities, try_propagate_cast};
pub use distinct::{DistinctStatistics, HLL_REGISTERS, HyperLogLog};
pub use geometry::{GeometryStats, GeometryStatsFlags, GeometryTypeSet};
pub use numeric::{NumericStats, NumericValue, StatsNative, maximum_value, minimum_value};
pub use serialize::{TableSample, deserialize_table_statistics, serialize_table_statistics};
pub use string::{
    LEGACY_MAX_STRING_MINMAX_SIZE, MAX_STRING_MINMAX_SIZE, MAXIMUM_MIN_STRING_LENGTH, StringStats, StringStatsType,
    StringStatsWriter, compare_string_stats,
};
pub use variant::{
    TYPED_VALUE_INDEX, UNTYPED_VALUE_INDEX, VariantShreddingState, VariantStats, find_child_stats,
    is_fully_shredded, statistics_propagate_to_variant, structured_type, typed_stats,
    wrap_shredded_levels,
};

use std::fmt;

use roastedduck_common::ByteString;
use roastedduck_types::{LogicalType, LogicalTypeId, PhysicalType, Value};

/// What a filter evaluates to on a set of values, judged from statistics
/// (DuckDB's `FilterPropagateResult`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FilterPropagateResult {
    NoPruningPossible,
    FilterAlwaysTrue,
    FilterAlwaysFalse,
    FilterTrueOrNull,
    FilterFalseOrNull,
}

impl FilterPropagateResult {
    /// Whether no value passes the filter: it is false or NULL everywhere.
    pub const fn matches_nothing(self) -> bool {
        matches!(self, Self::FilterAlwaysFalse | Self::FilterFalseOrNull)
    }
}

/// How two statistics are merged (DuckDB's `StatsMergeType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StatsMergeType {
    /// The two sides describe different values: totals add up.
    MergeStats,
    /// One side may describe values the other already counts (updated row groups): the
    /// bounds widen, totals become unknown.
    ExpandBounds,
}

/// The kind of type-specific statistics (DuckDB's `StatisticsType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StatisticsType {
    Numeric,
    String,
    List,
    Struct,
    Base,
    Array,
    Geometry,
    Variant,
}

impl StatisticsType {
    /// The statistics kind used for values of `ty` (`BaseStatistics::GetStatsType`).
    pub fn of(ty: &LogicalType) -> Self {
        match ty.id() {
            LogicalTypeId::SqlNull => return Self::Base,
            LogicalTypeId::Geometry => return Self::Geometry,
            LogicalTypeId::Variant => return Self::Variant,
            _ => {}
        }
        match ty.physical_type() {
            PhysicalType::Bool
            | PhysicalType::Int8
            | PhysicalType::Int16
            | PhysicalType::Int32
            | PhysicalType::Int64
            | PhysicalType::UInt8
            | PhysicalType::UInt16
            | PhysicalType::UInt32
            | PhysicalType::UInt64
            | PhysicalType::Int128
            | PhysicalType::UInt128
            | PhysicalType::Float
            | PhysicalType::Double
            | PhysicalType::Interval => Self::Numeric,
            PhysicalType::Varchar => Self::String,
            PhysicalType::Struct => Self::Struct,
            PhysicalType::List => Self::List,
            PhysicalType::Array => Self::Array,
            _ => Self::Base,
        }
    }
}

/// Type-specific part of [`BaseStatistics`].
#[derive(Clone, Debug, PartialEq)]
pub enum StatsData {
    /// No type-specific statistics (validity, bit, ...).
    Base,
    Numeric(NumericStats),
    String(StringStats),
    Geometry(GeometryStats),
    /// The statistics of all list elements.
    List(Box<BaseStatistics>),
    /// One entry per struct field.
    Struct(Vec<BaseStatistics>),
    /// The statistics of all array elements.
    Array(Box<BaseStatistics>),
    Variant(Box<VariantStats>),
}

/// Statistics of a set of values of one type (DuckDB's `BaseStatistics`).
#[derive(Clone, Debug, PartialEq)]
pub struct BaseStatistics {
    ty: LogicalType,
    has_null: bool,
    has_no_null: bool,
    distinct_count: u64,
    data: StatsData,
}

/// Initial state of new statistics.
#[derive(Clone, Copy)]
enum Init {
    Empty,
    Unknown,
}

fn construct(ty: &LogicalType, init: Init) -> StatsData {
    match StatisticsType::of(ty) {
        StatisticsType::Numeric => StatsData::Numeric(match init {
            Init::Empty => NumericStats::empty(ty),
            Init::Unknown => NumericStats::unknown(),
        }),
        StatisticsType::String => StatsData::String(match init {
            Init::Empty => StringStats::empty(),
            Init::Unknown => StringStats::unknown(),
        }),
        StatisticsType::Geometry => StatsData::Geometry(match init {
            Init::Empty => GeometryStats::empty(),
            Init::Unknown => GeometryStats::unknown(),
        }),
        StatisticsType::List => {
            let child = ty.child_type().cloned().unwrap_or_default();
            StatsData::List(Box::new(BaseStatistics::create(child, init)))
        }
        StatisticsType::Array => {
            let child = ty
                .array_child()
                .map(|(child, _)| child.clone())
                .unwrap_or_default();
            StatsData::Array(Box::new(BaseStatistics::create(child, init)))
        }
        StatisticsType::Struct => StatsData::Struct(
            ty.struct_children()
                .unwrap_or_default()
                .iter()
                .map(|(_, child)| BaseStatistics::create(child.clone(), init))
                .collect(),
        ),
        StatisticsType::Variant => StatsData::Variant(Box::new(match init {
            Init::Empty => VariantStats::empty(),
            Init::Unknown => VariantStats::unknown(),
        })),
        StatisticsType::Base => StatsData::Base,
    }
}

/// A value of the statistics as DuckDB prints it (`Value::ToString`).
fn value_text(value: Option<Value>) -> String {
    match value {
        Some(value) if !value.is_null() => value.to_varchar().unwrap_or_default(),
        _ => "NULL".to_owned(),
    }
}

/// The bytes of a string statistics bound up to the first zero (`Blob::ToString` of
/// `GetValidMinMaxSubstring`).
fn bound_text(bytes: &[u8]) -> String {
    let len = bytes.iter().position(|&byte| byte == 0).unwrap_or(bytes.len());
    let mut result = String::new();
    for &byte in &bytes[..len] {
        if (32..=126).contains(&byte) && !matches!(byte, b'\\' | b'\'' | b'"') {
            result.push(char::from(byte));
        } else {
            let _ = fmt::Write::write_fmt(&mut result, format_args!("\\x{byte:02X}"));
        }
    }
    result
}

impl BaseStatistics {
    /// DuckDB's `BaseStatistics::ToString`.
    fn write_statistics_bytes(&self, f: &mut ByteString) -> fmt::Result {
        use roastedduck_common::byte_write as write;
        match &self.data {
            StatsData::Base => {}
            StatsData::Numeric(numeric) => write!(
                f,
                "[Min: {}, Max: {}]",
                value_text(numeric.min.map(|min| min.to_value(&self.ty))),
                value_text(numeric.max.map(|max| max.to_value(&self.ty)))
            )?,
            StatsData::String(string) => write!(
                f,
                "[Min: {}, Max: {}, Has Unicode: {}, Max String Length: {}]",
                bound_text(&string.legacy_bound(true)),
                bound_text(&string.legacy_bound(false)),
                string.has_unicode,
                if string.has_max_string_length {
                    string.max_string_length.to_string()
                } else {
                    "?".to_owned()
                }
            )?,
            StatsData::Geometry(geometry) => write!(f, "{geometry}")?,
            StatsData::Variant(variant) => write!(f, "{variant}")?,
            StatsData::List(child) | StatsData::Array(child) => write!(f, "[{child}]")?,
            StatsData::Struct(children) => {
                f.write_bytes(" {")?;
                let names = self.ty.struct_children().unwrap_or_default();
                for (index, child) in children.iter().enumerate() {
                    if index > 0 {
                        f.write_bytes(", ")?;
                    }
                    let name = names
                        .get(index)
                        .map_or(b"".as_slice(), |(name, _)| name.as_bytes());
                    write!(f, "{name}: {child}")?;
                }
                f.write_bytes("}")?;
            }
        }
        write!(
            f,
            "[Has Null: {}, Has No Null: {}]",
            self.has_null, self.has_no_null
        )?;
        if self.distinct_count > 0 {
            write!(f, "[Approx Unique: {}]", self.distinct_count)?;
        }
        Ok(())
    }
}

/// The text of a string bound (`Blob::ToString` of the bound's `string_t`).
fn blob_text(bytes: &[u8]) -> Value {
    let mut out = Vec::with_capacity(roastedduck_types::blob::text_len(bytes));
    roastedduck_types::blob::write_text(bytes, &mut out);
    // `write_text` escapes every non-printable byte, so the text is ASCII.
    Value::varchar(String::from_utf8_lossy(&out))
}

impl BaseStatistics {
    /// DuckDB 2.0.1's `BaseStatistics::ToStruct` (`base_statistics.cpp`): the statistics
    /// as a STRUCT value, with the type-specific fields first (`NumericStats::ToStruct`,
    /// `StringStats::ToStruct`, ...) and then `has_null`, `has_no_null` and, when
    /// known, `approx_unique`. `stats()` returns it cast to VARIANT.
    pub fn to_struct(&self) -> Value {
        let mut children = self.type_struct_fields();
        children.push(("has_null".into(), Value::boolean(self.has_null)));
        children.push(("has_no_null".into(), Value::boolean(self.has_no_null)));
        if self.distinct_count > 0 {
            children.push(("approx_unique".into(), Value::ubigint(self.distinct_count)));
        }
        Value::struct_value(children)
    }

    /// The type-specific fields of [`Self::to_struct`].
    fn type_struct_fields(&self) -> Vec<(ByteString, Value)> {
        let mut result: Vec<(ByteString, Value)> = Vec::new();
        match &self.data {
            StatsData::Base => {}
            // `NumericStats::ToStruct`: `HasMinMax` guards `MinOrNull` / `MaxOrNull`.
            StatsData::Numeric(numeric) => {
                if self.ty.id() != LogicalTypeId::SqlNull
                    && numeric.has_min_max()
                    && let (Some(min), Some(max)) = (numeric.min, numeric.max)
                {
                    result.push(("min".into(), min.to_value(&self.ty)));
                    result.push(("max".into(), max.to_value(&self.ty)));
                }
            }
            // `StringStats::ToStruct`.
            StatsData::String(string) => {
                if let (Some(min), Some(max)) = (string.min(), string.max()) {
                    result.push(("min".into(), blob_text(min)));
                    result.push(("max".into(), blob_text(max)));
                }
                result.push(("has_unicode".into(), Value::boolean(string.has_unicode)));
                if let Some(min_length) = string.min_string_length() {
                    result.push(("min_string_length".into(), Value::ubigint(u64::from(min_length))));
                }
                if string.has_max_string_length {
                    result.push((
                        "max_string_length".into(),
                        Value::ubigint(u64::from(string.max_string_length)),
                    ));
                }
                if let Some(total) = string.total_string_length() {
                    result.push(("total_string_length".into(), Value::ubigint(total)));
                }
            }
            // `ListStats::ToStruct` / `ArrayStats::ToStruct`.
            StatsData::List(child) | StatsData::Array(child) => {
                result.push(("child_stats".into(), child.to_struct()));
            }
            // `StructStats::ToStruct`.
            StatsData::Struct(children) => {
                let names = self.ty.struct_children().unwrap_or_default();
                let info = names
                    .iter()
                    .zip(children)
                    .map(|((name, _), child)| (name.clone(), child.to_struct()))
                    .collect();
                result.push(("child_stats".into(), Value::struct_value(info)));
            }
            // `GeometryStats::ToStruct`.
            StatsData::Geometry(geometry) => {
                let extent = &geometry.extent;
                let mut fields: Vec<(ByteString, Value)> = vec![
                    ("x_min".into(), Value::double(extent.x_min)),
                    ("x_max".into(), Value::double(extent.x_max)),
                    ("y_min".into(), Value::double(extent.y_min)),
                    ("y_max".into(), Value::double(extent.y_max)),
                ];
                if extent.z_min.is_finite() || extent.z_max.is_finite() {
                    fields.push(("z_min".into(), Value::double(extent.z_min)));
                    fields.push(("z_max".into(), Value::double(extent.z_max)));
                }
                if extent.m_min.is_finite() || extent.m_max.is_finite() {
                    fields.push(("m_min".into(), Value::double(extent.m_min)));
                    fields.push(("m_max".into(), Value::double(extent.m_max)));
                }
                result.push(("extent".into(), Value::struct_value(fields)));
                let flags = &geometry.flags;
                result.push(("has_empty_geom".into(), Value::boolean(flags.has_empty_geometry())));
                result.push(("has_non_empty_geom".into(), Value::boolean(flags.has_non_empty_geometry())));
                result.push(("has_empty_part".into(), Value::boolean(flags.has_empty_part())));
                result.push(("has_non_empty_part".into(), Value::boolean(flags.has_non_empty_part())));
            }
            // `VariantStats::ToStruct`.
            StatsData::Variant(variant) => {
                result.push((
                    "shredding_state".into(),
                    Value::varchar(variant.shredding_state.name()),
                ));
                if let Some(shredded) = variant.shredded_stats() {
                    if let Some(fully) = shredded_stats_struct(shredded, true) {
                        result.push(("fully_shredded".into(), fully));
                    }
                    if let Some(partially) = shredded_stats_struct(shredded, false) {
                        result.push(("partially_shredded".into(), partially));
                    }
                }
            }
        }
        result
    }
}

/// `GetShreddedStatsStruct` (`variant_stats.cpp`): the statistics of the levels of a
/// shredded VARIANT that are (or are not) fully shredded; `None` for none.
fn shredded_stats_struct(stats: &BaseStatistics, fully_shredded: bool) -> Option<Value> {
    if is_fully_shredded(stats) != fully_shredded {
        return None;
    }
    let typed = typed_stats(stats);
    match typed.ty.id() {
        LogicalTypeId::List => {
            let child = shredded_stats_struct(typed.child()?, fully_shredded)?;
            Some(Value::struct_value(vec![("child_stats".into(), child)]))
        }
        LogicalTypeId::Struct => {
            let fields = typed.ty.struct_children().unwrap_or_default();
            let children = typed.struct_children().unwrap_or_default();
            let mut indices: Vec<usize> = (0..fields.len()).collect();
            indices.sort_by(|&a, &b| fields[a].0.as_bytes().cmp(fields[b].0.as_bytes()));
            let result: Vec<(ByteString, Value)> = indices
                .into_iter()
                .filter_map(|index| {
                    let entry = shredded_stats_struct(children.get(index)?, fully_shredded)?;
                    Some((fields[index].0.clone(), entry))
                })
                .collect();
            (!result.is_empty()).then(|| Value::struct_value(result))
        }
        _ => Some(Value::struct_value(vec![
            ("type".into(), Value::varchar(typed.ty.to_string())),
            ("stats".into(), typed.to_struct()),
        ])),
    }
}

trait StatisticsByteWriter {
    fn write_bytes(&mut self, bytes: impl AsRef<[u8]>) -> fmt::Result;
}
impl StatisticsByteWriter for ByteString {
    fn write_bytes(&mut self, bytes: impl AsRef<[u8]>) -> fmt::Result {
        self.push_bytes(bytes);
        Ok(())
    }
}
impl BaseStatistics {
    pub fn to_bytes(&self) -> ByteString {
        let mut out = ByteString::new();
        let _ = self.write_statistics_bytes(&mut out);
        out
    }
}
impl roastedduck_common::byte_format::NativeByteFormat for BaseStatistics {
    fn append_native_bytes(&self, output: &mut ByteString) {
        let _ = self.write_statistics_bytes(output);
    }
}
impl fmt::Display for BaseStatistics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bytes = self.to_bytes();
        f.write_str(bytes.to_str().map_err(|_| fmt::Error)?)
    }
}

impl BaseStatistics {
    fn create(ty: LogicalType, init: Init) -> Self {
        let data = construct(&ty, init);
        let unknown = matches!(init, Init::Unknown);
        Self {
            ty,
            has_null: unknown,
            has_no_null: unknown,
            distinct_count: 0,
            data,
        }
    }

    /// Statistics of an empty set: no NULLs, no values, empty ranges (`CreateEmpty`).
    pub fn create_empty(ty: LogicalType) -> Self {
        Self::create(ty, Init::Empty)
    }

    /// Statistics that admit any value (`CreateUnknown`).
    pub fn create_unknown(ty: LogicalType) -> Self {
        Self::create(ty, Init::Unknown)
    }

    /// Merges only the NULL flags of `other` (the statistics of a validity column).
    pub fn merge_validity(&mut self, other: &Self) {
        self.has_null |= other.has_null;
        self.has_no_null |= other.has_no_null;
    }

    /// Statistics of a single constant value (`BaseStatistics::FromConstant`).
    pub fn from_constant(value: &Value) -> Self {
        let mut stats = Self::create_empty(value.logical_type().clone());
        stats.update_from_value(value);
        stats.distinct_count = 1;
        if value.is_null() {
            stats.has_null = true;
            stats.has_no_null = false;
        } else {
            stats.has_null = false;
            stats.has_no_null = true;
        }
        stats
    }

    fn update_from_value(&mut self, value: &Value) {
        match &mut self.data {
            StatsData::Numeric(numeric) => {
                let bound = NumericValue::from_value(value);
                numeric.min = bound;
                numeric.max = bound;
            }
            StatsData::String(string) => {
                if let Some(bytes) = value.as_bytes() {
                    *string = StringStats::from_constant(bytes, value.logical_type().id() == LogicalTypeId::Varchar);
                }
            }
            StatsData::Geometry(geometry) => {
                if !value.is_null()
                    && let Some(bytes) = value.as_bytes()
                {
                    geometry.update(bytes);
                }
            }
            StatsData::List(child) | StatsData::Array(child) => {
                for element in value.children().unwrap_or_default() {
                    child.merge(&Self::from_constant(element));
                }
            }
            StatsData::Struct(children) => {
                let fields = value.children().unwrap_or_default();
                for (index, child) in children.iter_mut().enumerate() {
                    *child = match fields.get(index) {
                        Some(field) if !value.is_null() => Self::from_constant(field),
                        _ => Self::from_constant(&Value::null(child.ty.clone())),
                    };
                }
            }
            StatsData::Variant(variant) => {
                let ty = roastedduck_types::variant::unshredded_type();
                let unshredded = match value.children() {
                    Some(children) if !value.is_null() => Value::from_children(ty, children.to_vec()),
                    _ => Value::null(ty),
                };
                variant.unshredded = Self::from_constant(&unshredded);
            }
            StatsData::Base => {}
        }
    }

    pub fn logical_type(&self) -> &LogicalType {
        &self.ty
    }

    pub fn stats_type(&self) -> StatisticsType {
        StatisticsType::of(&self.ty)
    }

    pub fn data(&self) -> &StatsData {
        &self.data
    }

    pub fn data_mut(&mut self) -> &mut StatsData {
        &mut self.data
    }

    /// Whether the values may contain NULLs.
    pub fn can_have_null(&self) -> bool {
        self.has_null
    }

    /// Whether the values may contain non-NULL values.
    pub fn can_have_no_null(&self) -> bool {
        self.has_no_null
    }

    /// Marks that this level contains NULLs (`SetHasNullFast`).
    #[inline]
    pub fn set_has_null_fast(&mut self) {
        self.has_null = true;
    }

    /// Marks that this level contains non-NULL values (`SetHasNoNullFast`).
    #[inline]
    pub fn set_has_no_null_fast(&mut self) {
        self.has_no_null = true;
    }

    /// Marks that the values may contain NULLs, including struct fields and the
    /// unshredded data of a VARIANT (`SetHasNull`).
    pub fn set_has_null(&mut self) {
        self.has_null = true;
        match &mut self.data {
            StatsData::Struct(children) => children.iter_mut().for_each(Self::set_has_null),
            StatsData::Variant(variant) => variant.unshredded.set_has_null(),
            _ => {}
        }
    }

    /// Marks that the values may contain non-NULLs, including struct fields and the
    /// unshredded data of a VARIANT (`SetHasNoNull`).
    pub fn set_has_no_null(&mut self) {
        self.has_no_null = true;
        match &mut self.data {
            StatsData::Struct(children) => children.iter_mut().for_each(Self::set_has_no_null),
            StatsData::Variant(variant) => variant.unshredded.set_has_no_null(),
            _ => {}
        }
    }

    /// Overrides both NULL flags.
    pub fn set_validity(&mut self, has_null: bool, has_no_null: bool) {
        self.has_null = has_null;
        self.has_no_null = has_no_null;
    }

    pub fn distinct_count(&self) -> u64 {
        self.distinct_count
    }

    pub fn set_distinct_count(&mut self, count: u64) {
        self.distinct_count = count;
    }

    /// Whether every value is the same, so that a segment of them is stored as a constant
    /// (`IsConstant`); INTERVAL segments have no constant compression.
    pub fn is_constant(&self) -> bool {
        if self.ty.id() == LogicalTypeId::Validity {
            return self.has_null != self.has_no_null;
        }
        match &self.data {
            StatsData::Numeric(numeric) => self.ty.physical_type() != PhysicalType::Interval && numeric.is_constant(),
            _ => false,
        }
    }

    /// Merges `other` (statistics of more values of the same type) into this.
    pub fn merge(&mut self, other: &Self) {
        self.merge_with(other, StatsMergeType::MergeStats);
    }

    /// Merges `other` into this (`BaseStatistics::Merge`); `merge_type` says whether the
    /// two may describe the same values.
    pub fn merge_with(&mut self, other: &Self, merge_type: StatsMergeType) {
        self.has_null |= other.has_null;
        self.has_no_null |= other.has_no_null;
        if other.ty.id() == LogicalTypeId::Validity || other.ty.id() == LogicalTypeId::SqlNull {
            return;
        }
        match (&mut self.data, &other.data) {
            (StatsData::Numeric(own), StatsData::Numeric(theirs)) => own.merge(theirs),
            (StatsData::String(own), StatsData::String(theirs)) => own.merge(theirs, merge_type),
            (StatsData::Geometry(own), StatsData::Geometry(theirs)) => own.merge(theirs),
            (StatsData::List(own), StatsData::List(theirs))
            | (StatsData::Array(own), StatsData::Array(theirs)) => own.merge_with(theirs, merge_type),
            (StatsData::Struct(own), StatsData::Struct(theirs)) => {
                for (own, theirs) in own.iter_mut().zip(theirs) {
                    own.merge_with(theirs, merge_type);
                }
            }
            (StatsData::Variant(own), StatsData::Variant(theirs)) => own.merge(theirs),
            _ => {}
        }
    }

    /// Whether these are, at any level, statistics of shredded VARIANTs with values that are
    /// stored unshredded.
    pub(crate) fn has_unshredded_variants(&self) -> bool {
        match &self.data {
            StatsData::Variant(variant) => variant.is_shredded() && variant.unshredded.can_have_no_null(),
            StatsData::List(child) | StatsData::Array(child) => child.has_unshredded_variants(),
            StatsData::Struct(children) => children.iter().any(Self::has_unshredded_variants),
            _ => false,
        }
    }

    /// Numeric min/max, for numeric statistics.
    pub fn numeric(&self) -> Option<&NumericStats> {
        match &self.data {
            StatsData::Numeric(numeric) => Some(numeric),
            _ => None,
        }
    }

    pub fn numeric_mut(&mut self) -> Option<&mut NumericStats> {
        match &mut self.data {
            StatsData::Numeric(numeric) => Some(numeric),
            _ => None,
        }
    }

    /// String prefixes and lengths, for string statistics.
    pub fn string(&self) -> Option<&StringStats> {
        match &self.data {
            StatsData::String(string) => Some(string),
            _ => None,
        }
    }

    pub fn string_mut(&mut self) -> Option<&mut StringStats> {
        match &mut self.data {
            StatsData::String(string) => Some(string),
            _ => None,
        }
    }

    /// Bounding box, types and emptiness, for GEOMETRY statistics (`GeometryStats`).
    pub fn geometry(&self) -> Option<&GeometryStats> {
        match &self.data {
            StatsData::Geometry(geometry) => Some(geometry),
            _ => None,
        }
    }

    pub fn geometry_mut(&mut self) -> Option<&mut GeometryStats> {
        match &mut self.data {
            StatsData::Geometry(geometry) => Some(geometry),
            _ => None,
        }
    }

    /// Copies the NULL flags and distinct count of `other` (`CopyBase`).
    pub fn copy_base(&mut self, other: &Self) {
        self.has_null = other.has_null;
        self.has_no_null = other.has_no_null;
        self.distinct_count = other.distinct_count;
    }

    /// The element statistics of a LIST or ARRAY.
    pub fn child(&self) -> Option<&Self> {
        match &self.data {
            StatsData::List(child) | StatsData::Array(child) => Some(child),
            _ => None,
        }
    }

    pub fn child_mut(&mut self) -> Option<&mut Self> {
        match &mut self.data {
            StatsData::List(child) | StatsData::Array(child) => Some(child),
            _ => None,
        }
    }

    /// The field statistics of a STRUCT.
    pub fn struct_children(&self) -> Option<&[Self]> {
        match &self.data {
            StatsData::Struct(children) => Some(children),
            _ => None,
        }
    }

    pub fn struct_children_mut(&mut self) -> Option<&mut [Self]> {
        match &mut self.data {
            StatsData::Struct(children) => Some(children),
            _ => None,
        }
    }

    /// The minimum as a value of the column type, if known (`NumericStats::Min`).
    pub fn numeric_min(&self) -> Option<Value> {
        self.numeric()?.min.map(|min| min.to_value(&self.ty))
    }

    /// The maximum as a value of the column type, if known (`NumericStats::Max`).
    pub fn numeric_max(&self) -> Option<Value> {
        self.numeric()?.max.map(|max| max.to_value(&self.ty))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_statistics_merge_children() {
        let ty = LogicalType::struct_type(vec![
            ("a".into(), LogicalType::INTEGER),
            ("b".into(), LogicalType::VARCHAR),
        ]);
        let mut stats = BaseStatistics::create_empty(ty);
        let value = Value::struct_value(vec![
            ("a".into(), Value::integer(4)),
            ("b".into(), Value::varchar("x")),
        ]);
        stats.merge(&BaseStatistics::from_constant(&value));
        let children = stats.struct_children().unwrap();
        assert_eq!(children[0].numeric_min(), Some(Value::integer(4)));
        assert_eq!(children[1].string().unwrap().min(), Some(&b"x"[..]));
        assert!(stats.can_have_no_null());
        assert!(!stats.can_have_null());
    }

    #[test]
    fn validity_statistics_are_constant_when_uniform() {
        let mut stats = BaseStatistics::create_empty(LogicalType::simple(LogicalTypeId::Validity));
        stats.set_has_no_null_fast();
        assert!(stats.is_constant());
        stats.set_has_null_fast();
        assert!(!stats.is_constant());
    }
}
