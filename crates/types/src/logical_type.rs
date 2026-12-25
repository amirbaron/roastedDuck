use std::fmt;
use std::sync::Arc;

use crate::identifier::{sql_identifier_bytes as sql_identifier, write_quoted};
use crate::{
    AnyTypeInfo, ArrayTypeInfo, DecimalTypeInfo, EnumTypeInfo, ExtraTypeInfo, IntegerLiteralTypeInfo,
    ListTypeInfo, LogicalTypeId, PhysicalType, StructTypeInfo, TypeInfo, Value,
};
use roastedduck_common::{ByteString, byte_write as write};

/// A SQL type: an id plus optional parameters, cheap to clone.
///
/// The parameters are DuckDB's `ExtraTypeInfo`: the subclass-specific data in
/// [`TypeInfo`] plus the members every info carries (an alias such as `JSON` on a
/// `VARCHAR`, and extension metadata).
///
/// Equality is DuckDB's `LogicalType::operator==`: a VARCHAR's collation does not count,
/// and a parameterless info (STRING or GENERIC) equals no info unless it carries an alias
/// or extension metadata.
#[derive(Clone)]
pub struct LogicalType {
    id: LogicalTypeId,
    info: Option<Info>,
}

/// The parameters of a [`LogicalType`].
#[derive(Clone)]
enum Info {
    /// Parameters shared through a reference count.
    Shared(Arc<ExtraTypeInfo>),
    /// The interned parameters of a plain DECIMAL. Vectors clone their type all the
    /// time; with a shared reference count, threads cloning the same DECIMAL type would
    /// contend on it.
    Static(&'static ExtraTypeInfo),
}

impl Info {
    fn new(info: ExtraTypeInfo) -> Self {
        if let TypeInfo::Decimal(DecimalTypeInfo { width, scale }) = info.kind
            && info.alias.is_empty()
            && info.extension_info.is_none()
            && let Some(interned) = interned_decimal(width, scale)
        {
            return Self::Static(interned);
        }
        Self::Shared(Arc::new(info))
    }

    fn get(&self) -> &ExtraTypeInfo {
        match self {
            Self::Shared(info) => info,
            Self::Static(info) => info,
        }
    }

    fn into_inner(self) -> ExtraTypeInfo {
        match self {
            Self::Shared(info) => Arc::unwrap_or_clone(info),
            Self::Static(info) => info.clone(),
        }
    }
}

/// The largest DECIMAL width (`DecimalType::MAX_WIDTH_DECIMAL`).
const MAX_DECIMAL_WIDTH: u8 = 38;

/// The parameters of every plain `DECIMAL(width, scale)`, created once.
fn interned_decimal(width: u8, scale: u8) -> Option<&'static ExtraTypeInfo> {
    static DECIMALS: std::sync::OnceLock<Box<[ExtraTypeInfo]>> = std::sync::OnceLock::new();
    if width > MAX_DECIMAL_WIDTH || scale > MAX_DECIMAL_WIDTH {
        return None;
    }
    let side = usize::from(MAX_DECIMAL_WIDTH) + 1;
    let all = DECIMALS.get_or_init(|| {
        (0..side * side)
            .map(|index| ExtraTypeInfo {
                alias: ByteString::new(),
                extension_info: None,
                kind: TypeInfo::Decimal(DecimalTypeInfo {
                    width: (index / side) as u8,
                    scale: (index % side) as u8,
                }),
            })
            .collect()
    });
    all.get(usize::from(width) * side + usize::from(scale))
}

impl LogicalType {
    // Parameterless types, named like DuckDB's `LogicalType::INTEGER` etc.
    pub const INVALID: Self = Self::simple(LogicalTypeId::Invalid);
    pub const SQLNULL: Self = Self::simple(LogicalTypeId::SqlNull);
    pub const UNKNOWN: Self = Self::simple(LogicalTypeId::Unknown);
    pub const BOOLEAN: Self = Self::simple(LogicalTypeId::Boolean);
    pub const TINYINT: Self = Self::simple(LogicalTypeId::TinyInt);
    pub const SMALLINT: Self = Self::simple(LogicalTypeId::SmallInt);
    pub const INTEGER: Self = Self::simple(LogicalTypeId::Integer);
    pub const BIGINT: Self = Self::simple(LogicalTypeId::BigInt);
    pub const HUGEINT: Self = Self::simple(LogicalTypeId::HugeInt);
    pub const UTINYINT: Self = Self::simple(LogicalTypeId::UTinyInt);
    pub const USMALLINT: Self = Self::simple(LogicalTypeId::USmallInt);
    pub const UINTEGER: Self = Self::simple(LogicalTypeId::UInteger);
    pub const UBIGINT: Self = Self::simple(LogicalTypeId::UBigInt);
    pub const UHUGEINT: Self = Self::simple(LogicalTypeId::UHugeInt);
    pub const FLOAT: Self = Self::simple(LogicalTypeId::Float);
    pub const DOUBLE: Self = Self::simple(LogicalTypeId::Double);
    pub const VARCHAR: Self = Self::simple(LogicalTypeId::Varchar);
    pub const BLOB: Self = Self::simple(LogicalTypeId::Blob);
    pub const DATE: Self = Self::simple(LogicalTypeId::Date);
    pub const TIME: Self = Self::simple(LogicalTypeId::Time);
    pub const TIMESTAMP: Self = Self::simple(LogicalTypeId::Timestamp);
    pub const INTERVAL: Self = Self::simple(LogicalTypeId::Interval);
    pub const GEOMETRY: Self = Self::simple(LogicalTypeId::Geometry);
    pub const STRING_LITERAL: Self = Self::simple(LogicalTypeId::StringLiteral);
    pub const ANY: Self = Self::simple(LogicalTypeId::Any);
    pub const CHAR: Self = Self::simple(LogicalTypeId::Char);
    pub const TIME_NS: Self = Self::simple(LogicalTypeId::TimeNs);
    pub const TIME_TZ: Self = Self::simple(LogicalTypeId::TimeTz);
    pub const TIMESTAMP_S: Self = Self::simple(LogicalTypeId::TimestampSec);
    pub const TIMESTAMP_MS: Self = Self::simple(LogicalTypeId::TimestampMs);
    pub const TIMESTAMP_NS: Self = Self::simple(LogicalTypeId::TimestampNs);
    pub const TIMESTAMP_TZ: Self = Self::simple(LogicalTypeId::TimestampTz);
    pub const TIMESTAMP_TZ_NS: Self = Self::simple(LogicalTypeId::TimestampTzNs);
    pub const UUID: Self = Self::simple(LogicalTypeId::Uuid);
    pub const BIT: Self = Self::simple(LogicalTypeId::Bit);
    pub const BIGNUM: Self = Self::simple(LogicalTypeId::Bignum);
    pub const POINTER: Self = Self::simple(LogicalTypeId::Pointer);

    /// Maximum number of members in a tagged union.
    pub const MAX_UNION_MEMBERS: usize = 255;

    /// DuckDB's maximum DECIMAL width.
    pub const MAX_DECIMAL_WIDTH: u8 = 38;

    /// A type without parameters.
    pub const fn simple(id: LogicalTypeId) -> Self {
        Self { id, info: None }
    }

    /// `DECIMAL(width, scale)`.
    pub fn decimal(width: u8, scale: u8) -> Self {
        Self::with_info(
            LogicalTypeId::Decimal,
            TypeInfo::Decimal(DecimalTypeInfo { width, scale }),
        )
    }

    /// `child[]`.
    pub fn list(child: Self) -> Self {
        Self::with_info(
            LogicalTypeId::List,
            TypeInfo::List(ListTypeInfo { child_type: child }),
        )
    }

    /// `child[size]`.
    pub fn array(child: Self, size: u32) -> Self {
        Self::with_info(
            LogicalTypeId::Array,
            TypeInfo::Array(ArrayTypeInfo {
                child_type: child,
                size,
            }),
        )
    }

    /// `STRUCT(name type, ...)`; a struct without any member names is a TUPLE
    /// (`LogicalType::STRUCT`).
    pub fn struct_type(children: Vec<(ByteString, Self)>) -> Self {
        let id = if all_unnamed(&children) {
            LogicalTypeId::Tuple
        } else {
            LogicalTypeId::Struct
        };
        Self::with_info(
            id,
            TypeInfo::Struct(StructTypeInfo {
                child_types: children,
            }),
        )
    }

    /// `TUPLE(type, ...)`: an unnamed struct, its members' names are empty
    /// (`LogicalType::TUPLE`).
    pub fn tuple(children: Vec<Self>) -> Self {
        Self::with_info(
            LogicalTypeId::Tuple,
            TypeInfo::Struct(StructTypeInfo {
                child_types: children
                    .into_iter()
                    .map(|child| (ByteString::new(), child))
                    .collect(),
            }),
        )
    }

    /// A STRUCT or TUPLE like this one, with other children (a TUPLE drops their names).
    #[must_use]
    pub fn with_struct_children(&self, children: Vec<(ByteString, Self)>) -> Self {
        if self.id == LogicalTypeId::Tuple {
            Self::tuple(children.into_iter().map(|(_, child)| child).collect())
        } else {
            Self::struct_type(children)
        }
    }

    /// The members of a TUPLE named `element1`, `element2`, ... (a STRUCT's as they are;
    /// `TupleType::NamedChildren`).
    pub fn named_struct_children(&self) -> Vec<(ByteString, Self)> {
        self.struct_children()
            .unwrap_or_default()
            .iter()
            .enumerate()
            .map(|(index, (name, ty))| {
                let name = if name.is_empty() {
                    ByteString::from(format!("element{}", index + 1))
                } else {
                    name.clone()
                };
                (name, ty.clone())
            })
            .collect()
    }

    /// `AGGREGATE_STATE<function(arguments)::return_type>`: the exported state of an
    /// aggregate, stored as its raw bytes.
    pub fn aggregate_state(
        function_name: impl Into<String>,
        return_type: Self,
        bound_argument_types: Vec<Self>,
    ) -> Self {
        Self::with_info(
            LogicalTypeId::LegacyAggregateState,
            TypeInfo::AggregateState(crate::AggregateStateTypeInfo {
                function_name: function_name.into(),
                return_type,
                bound_argument_types,
            }),
        )
    }

    /// `MAP(key, value)`: a list of `{key, value}` structs.
    pub fn map(key: Self, value: Self) -> Self {
        let entry = Self::struct_type(vec![("key".into(), key), ("value".into(), value)]);
        Self::with_info(
            LogicalTypeId::Map,
            TypeInfo::List(ListTypeInfo { child_type: entry }),
        )
    }

    /// `UNION(name type, ...)`: a struct whose first, unnamed field is the member tag.
    pub fn union_type(members: Vec<(ByteString, Self)>) -> Self {
        let mut children = Vec::with_capacity(members.len() + 1);
        children.push((ByteString::new(), Self::UTINYINT));
        children.extend(members);
        Self::with_info(
            LogicalTypeId::Union,
            TypeInfo::Struct(StructTypeInfo {
                child_types: children,
            }),
        )
    }

    /// `VARIANT`: stored as keys, a children index, values and the data blob.
    pub fn variant() -> Self {
        let entries = |fields: [(&str, Self); 2]| {
            Self::list(Self::struct_type(
                fields
                    .into_iter()
                    .map(|(name, ty)| (ByteString::from(name), ty))
                    .collect(),
            ))
        };
        let children = vec![
            ("keys".into(), Self::list(Self::VARCHAR)),
            (
                "children".into(),
                entries([("keys_index", Self::UINTEGER), ("values_index", Self::UINTEGER)]),
            ),
            (
                "values".into(),
                entries([("type_id", Self::UTINYINT), ("byte_offset", Self::UINTEGER)]),
            ),
            ("data".into(), Self::BLOB),
        ];
        Self::with_info(
            LogicalTypeId::Variant,
            TypeInfo::Struct(StructTypeInfo {
                child_types: children,
            }),
        )
    }

    /// `GEOMETRY(crs)` (`LogicalType::GEOMETRY(const string &)`): the definition is kept in
    /// the normalized form `CoordinateReferenceSystem` parses it to; an empty one gives
    /// plain GEOMETRY. Fails on malformed WKT.
    pub fn geometry_with_crs(definition: impl Into<String>) -> roastedduck_common::Result<Self> {
        let definition = definition.into();
        if definition.is_empty() {
            return Ok(Self::GEOMETRY);
        }
        let crs = crate::geometry::Crs::parse(&definition)?;
        Ok(Self::with_info(
            LogicalTypeId::Geometry,
            TypeInfo::Geo(crate::GeoTypeInfo {
                crs: crate::CoordinateReferenceSystem {
                    definition: crs.definition,
                },
            }),
        ))
    }

    /// `INTEGER_LITERAL`: the literal value is kept so binding can pick the narrowest type.
    pub fn integer_literal(constant: Value) -> Self {
        Self::with_info(
            LogicalTypeId::IntegerLiteral,
            TypeInfo::IntegerLiteral(IntegerLiteralTypeInfo {
                constant_value: constant,
            }),
        )
    }

    /// `ANY` with a custom implicit cast score (DuckDB's `LogicalType::ANY_PARAMS`): an
    /// overload taking it loses to every overload whose casts cost less than `cast_score`.
    pub fn any_params(target_type: Self, cast_score: u64) -> Self {
        Self::with_info(
            LogicalTypeId::Any,
            TypeInfo::Any(AnyTypeInfo {
                target_type,
                cast_score,
            }),
        )
    }

    /// `ENUM('a', 'b', ...)`.
    pub fn enum_type(values: Vec<String>) -> Self {
        Self::enum_type_bytes(values.into_iter().map(Into::into).collect())
    }

    /// A native ENUM dictionary, including names received from a UNION or file codec.
    pub fn enum_type_bytes(values: Vec<ByteString>) -> Self {
        Self::with_info(LogicalTypeId::Enum, TypeInfo::Enum(EnumTypeInfo { values }))
    }

    /// A type with parameters (and no alias or extension metadata).
    pub fn with_info(id: LogicalTypeId, info: TypeInfo) -> Self {
        Self::from_parts(
            id,
            Some(ExtraTypeInfo {
                alias: ByteString::new(),
                extension_info: None,
                kind: info,
            }),
        )
    }

    /// A type from an id and DuckDB's complete `ExtraTypeInfo`.
    pub fn from_parts(id: LogicalTypeId, info: Option<ExtraTypeInfo>) -> Self {
        Self {
            id,
            info: info.map(Info::new),
        }
    }

    /// This type under an alias (`JSON` is `VARCHAR` aliased as `JSON`).
    #[must_use]
    pub fn with_alias(self, alias: impl Into<ByteString>) -> Self {
        let mut info = self.info.map_or_else(
            || ExtraTypeInfo {
                alias: ByteString::new(),
                extension_info: None,
                kind: TypeInfo::Generic,
            },
            Info::into_inner,
        );
        info.alias = alias.into();
        Self::from_parts(self.id, Some(info))
    }

    /// This type with extension metadata (`LogicalType::WithExtensionInfo`).
    #[must_use]
    pub fn with_extension_info(self, extension: crate::ExtensionTypeInfo) -> Self {
        let mut info = self.info.map_or_else(
            || ExtraTypeInfo {
                alias: ByteString::new(),
                extension_info: None,
                kind: TypeInfo::Generic,
            },
            Info::into_inner,
        );
        info.extension_info = Some(Box::new(extension));
        Self::from_parts(self.id, Some(info))
    }

    /// The extension metadata, if any (`LogicalType::GetExtensionInfo`).
    pub fn extension_info(&self) -> Option<&crate::ExtensionTypeInfo> {
        self.extra_info().and_then(|info| info.extension_info.as_deref())
    }

    /// Whether this is a DuckDB 2.0.1 aggregate state type: any type aliased
    /// `AGGREGATE_STATE` (`LogicalType::IsAggregateState`).
    pub fn is_aggregate_state(&self) -> bool {
        self.alias()
            .is_some_and(|alias| alias.as_bytes() == b"AGGREGATE_STATE")
    }

    /// Logical equality for comparison keys. Ordinary type equality omits
    /// VARCHAR collations, including those nested in container types.
    pub fn equals_including_collation(&self, other: &Self) -> bool {
        fn collation(ty: &LogicalType) -> &[u8] {
            match ty.info() {
                Some(TypeInfo::String(info)) => info.collation.as_bytes(),
                _ => b"",
            }
        }
        if self != other {
            return false;
        }
        let mut pending = Vec::new();
        let mut next = Some((self, other));
        while let Some((left, right)) = next {
            if left.id() == LogicalTypeId::Varchar && collation(left) != collation(right) {
                return false;
            }
            if let Some(pair) = left.child_type().zip(right.child_type()) {
                next = Some(pair);
                continue;
            }
            if let Some((lhs, rhs)) = left.struct_children().zip(right.struct_children()) {
                pending.extend(lhs.iter().zip(rhs).map(|(l, r)| (&l.1, &r.1)));
            }
            next = pending.pop();
        }
        true
    }

    /// DuckDB's `TypeVisitor::Contains`, visiting logical children in declaration order.
    /// MAP's entry struct and UNION's tag are physical details.
    pub fn contains_type(&self, mut predicate: impl FnMut(&Self) -> bool) -> bool {
        use LogicalTypeId as L;
        let mut pending = Vec::new();
        let mut next = Some(self);
        while let Some(ty) = next {
            if predicate(ty) {
                return true;
            }
            match ty.id() {
                L::List | L::Array => pending.extend(ty.child_type()),
                L::Struct | L::Tuple | L::Union => {
                    let fields = if ty.id() == L::Union {
                        ty.union_members()
                    } else {
                        ty.struct_children()
                    };
                    pending.extend(fields.unwrap_or_default().iter().rev().map(|(_, field)| field));
                }
                L::Map => {
                    if let Some((key, value)) = ty.map_key_value() {
                        pending.extend([value, key]);
                    }
                }
                _ => {}
            }
            next = pending.pop();
        }
        false
    }

    /// Whether the type contains no incomplete type: no INVALID, UNKNOWN, ANY or
    /// template, and every nested or DECIMAL type has its parameters
    /// (`LogicalType::IsComplete`).
    pub fn is_complete(&self) -> bool {
        use LogicalTypeId as L;
        match self.id {
            L::Invalid | L::Unknown | L::Any | L::Template => false,
            L::List | L::Map | L::Array => self.child_type().is_some_and(Self::is_complete),
            // Empty STRUCTs and TUPLEs are complete.
            L::Struct | L::Tuple => self
                .struct_children()
                .is_some_and(|children| children.iter().all(|(_, child)| child.is_complete())),
            L::Union => self.struct_children().is_some_and(|children| {
                !children.is_empty() && children.iter().all(|(_, child)| child.is_complete())
            }),
            L::Decimal => self.decimal_properties().is_some_and(|(width, scale)| {
                (1..=Self::MAX_DECIMAL_WIDTH).contains(&width) && scale <= width
            }),
            L::Enum => self.info().is_some(),
            _ => true,
        }
    }

    /// The type without its alias and extension metadata (the state layout of an
    /// aggregate state type).
    #[must_use]
    pub fn without_alias(&self) -> Self {
        match self.info.as_ref().map(Info::get) {
            Some(info) if !info.alias.is_empty() || info.extension_info.is_some() => {
                if matches!(info.kind, TypeInfo::Generic) {
                    Self::simple(self.id)
                } else {
                    Self::with_info(self.id, info.kind.clone())
                }
            }
            _ => self.clone(),
        }
    }

    /// The type id.
    pub const fn id(&self) -> LogicalTypeId {
        self.id
    }

    /// The subclass-specific parameters, if any.
    pub fn info(&self) -> Option<&TypeInfo> {
        self.info.as_ref().map(|info| &info.get().kind)
    }

    /// DuckDB's complete `ExtraTypeInfo`, including alias and extension metadata.
    pub fn extra_info(&self) -> Option<&ExtraTypeInfo> {
        self.info.as_ref().map(Info::get)
    }

    /// The alias, if one is set.
    pub fn alias(&self) -> Option<&ByteString> {
        self.extra_info()
            .map(|info| &info.alias)
            .filter(|alias| !alias.is_empty())
    }

    /// Whether this is the JSON type: VARCHAR with the `JSON` alias (`LogicalType::IsJSONType`).
    pub fn is_json_type(&self) -> bool {
        self.id() == LogicalTypeId::Varchar && self.alias().is_some_and(|alias| alias == "JSON")
    }

    /// `(width, scale)` of a DECIMAL type.
    pub fn decimal_properties(&self) -> Option<(u8, u8)> {
        match self.info() {
            Some(TypeInfo::Decimal(info)) => Some((info.width, info.scale)),
            _ => None,
        }
    }

    /// The element type of a LIST, MAP or ARRAY.
    pub fn child_type(&self) -> Option<&Self> {
        match self.info() {
            Some(TypeInfo::List(info)) => Some(&info.child_type),
            Some(TypeInfo::Array(info)) => Some(&info.child_type),
            _ => None,
        }
    }

    /// The `(name, type)` fields of a STRUCT or UNION (for UNION, the tag comes first).
    pub fn struct_children(&self) -> Option<&[(ByteString, Self)]> {
        match self.info() {
            Some(TypeInfo::Struct(info)) => Some(&info.child_types),
            _ => None,
        }
    }

    /// `(element type, size)` of an ARRAY; a size of 0 means "any size".
    pub fn array_child(&self) -> Option<(&Self, u32)> {
        match self.info() {
            Some(TypeInfo::Array(info)) => Some((&info.child_type, info.size)),
            _ => None,
        }
    }

    /// Whether this is a TUPLE: an unnamed struct (`ROW(1, 2)`, `StructType::IsUnnamed`).
    pub const fn is_unnamed_struct(&self) -> bool {
        matches!(self.id, LogicalTypeId::Tuple)
    }

    /// Whether this is a STRUCT or a TUPLE (`StructType::IsStruct`).
    pub const fn is_struct(&self) -> bool {
        matches!(self.id, LogicalTypeId::Struct | LogicalTypeId::Tuple)
    }

    /// The members of a UNION (without the tag field).
    pub fn union_members(&self) -> Option<&[(ByteString, Self)]> {
        match (self.id, self.info()) {
            (LogicalTypeId::Union, Some(TypeInfo::Struct(info))) => info.child_types.get(1..),
            _ => None,
        }
    }

    /// `(key type, value type)` of a MAP.
    pub fn map_key_value(&self) -> Option<(&Self, &Self)> {
        if self.id != LogicalTypeId::Map {
            return None;
        }
        match self.child_type()?.struct_children()? {
            [(_, key), (_, value)] => Some((key, value)),
            _ => None,
        }
    }

    /// The members of an ENUM type, in definition order.
    pub fn enum_values(&self) -> Option<&[ByteString]> {
        match self.info() {
            Some(TypeInfo::Enum(info)) => Some(&info.values),
            _ => None,
        }
    }

    /// The constant of an `INTEGER_LITERAL` type.
    pub fn integer_literal_value(&self) -> Option<&Value> {
        match self.info() {
            Some(TypeInfo::IntegerLiteral(info)) => Some(&info.constant_value),
            _ => None,
        }
    }

    /// The type an `INTEGER_LITERAL` has when used as-is (DuckDB's `IntegerLiteral::GetType`).
    pub fn integer_literal_type(&self) -> Option<&Self> {
        self.integer_literal_value().map(Value::logical_type)
    }

    /// `(width, scale)` of the DECIMAL that holds every value of a numeric type
    /// (DuckDB's `GetDecimalProperties`).
    pub fn numeric_decimal_properties(&self) -> Option<(u8, u8)> {
        use LogicalTypeId as L;
        let width = match self.id {
            L::Boolean => 1,
            L::TinyInt | L::UTinyInt => 3,
            L::SmallInt | L::USmallInt => 5,
            L::Integer | L::UInteger => 10,
            L::BigInt => 19,
            L::UBigInt => 20,
            L::HugeInt | L::UHugeInt => 38,
            L::Decimal => return self.decimal_properties(),
            L::IntegerLiteral => return self.integer_literal_type()?.numeric_decimal_properties(),
            _ => return None,
        };
        Some((width, 0))
    }

    /// Whether the type is fully specified (DuckDB's `LogicalTypeIsValid`): no `ANY`,
    /// `UNKNOWN` or `INVALID` anywhere, and parameterised types carry their parameters.
    pub fn is_valid(&self) -> bool {
        use LogicalTypeId as L;
        if matches!(
            self.id,
            L::Struct | L::Tuple | L::Union | L::Variant | L::List | L::Map | L::Array | L::Decimal
        ) && self.info().is_none()
        {
            return false;
        }
        match self.id {
            L::Any | L::Invalid | L::Unknown => false,
            L::Struct | L::Tuple | L::Union => self
                .struct_children()
                .is_none_or(|children| children.iter().all(|(_, ty)| ty.is_valid())),
            L::List | L::Map | L::Array => self.child_type().is_none_or(Self::is_valid),
            _ => true,
        }
    }

    /// The physical representation (DuckDB's `GetInternalType`).
    pub fn physical_type(&self) -> PhysicalType {
        use LogicalTypeId as L;
        match self.id {
            L::Boolean => PhysicalType::Bool,
            L::TinyInt => PhysicalType::Int8,
            L::UTinyInt => PhysicalType::UInt8,
            L::SmallInt => PhysicalType::Int16,
            L::USmallInt => PhysicalType::UInt16,
            L::SqlNull | L::Date | L::Integer => PhysicalType::Int32,
            L::UInteger => PhysicalType::UInt32,
            L::BigInt
            | L::Time
            | L::TimeNs
            | L::Timestamp
            | L::TimestampSec
            | L::TimestampNs
            | L::TimestampMs
            | L::TimeTz
            | L::TimestampTz
            | L::TimestampTzNs => PhysicalType::Int64,
            L::UBigInt | L::Pointer => PhysicalType::UInt64,
            L::UHugeInt => PhysicalType::UInt128,
            L::HugeInt | L::Uuid => PhysicalType::Int128,
            L::Float => PhysicalType::Float,
            L::Double => PhysicalType::Double,
            L::Decimal => match self.decimal_properties() {
                Some((w, _)) if w <= 4 => PhysicalType::Int16,
                Some((w, _)) if w <= 9 => PhysicalType::Int32,
                Some((w, _)) if w <= 18 => PhysicalType::Int64,
                Some((w, _)) if w <= 38 => PhysicalType::Int128,
                _ => PhysicalType::Invalid,
            },
            L::Bignum
            | L::Varchar
            | L::Char
            | L::Blob
            | L::Bit
            | L::Type
            | L::Geometry
            | L::LegacyAggregateState => PhysicalType::Varchar,
            L::Interval => PhysicalType::Interval,
            L::Union | L::Variant | L::Struct | L::Tuple => PhysicalType::Struct,
            L::List | L::Map => PhysicalType::List,
            L::Array => PhysicalType::Array,
            L::Validity => PhysicalType::Bit,
            L::Enum => match self.info() {
                Some(TypeInfo::Enum(info)) => info.dictionary_type(),
                _ => PhysicalType::Invalid,
            },
            L::Table
            | L::Lambda
            | L::Any
            | L::Invalid
            | L::Unknown
            | L::StringLiteral
            | L::IntegerLiteral
            | L::Unbound
            | L::Template => PhysicalType::Invalid,
        }
    }

    /// Whether this is an integer, floating-point or decimal type.
    pub fn is_numeric(&self) -> bool {
        use LogicalTypeId as L;
        matches!(
            self.id,
            L::TinyInt
                | L::SmallInt
                | L::Integer
                | L::BigInt
                | L::HugeInt
                | L::Float
                | L::Double
                | L::Decimal
                | L::UTinyInt
                | L::USmallInt
                | L::UInteger
                | L::UBigInt
                | L::UHugeInt
        )
    }

    /// Whether this is a date, time or timestamp type (`IsTemporal`).
    pub fn is_temporal(&self) -> bool {
        use LogicalTypeId as L;
        matches!(
            self.id,
            L::Date
                | L::Time
                | L::TimeNs
                | L::Timestamp
                | L::TimeTz
                | L::TimestampTz
                | L::TimestampTzNs
                | L::TimestampSec
                | L::TimestampMs
                | L::TimestampNs
        )
    }

    /// Whether this is a signed or unsigned integer type.
    pub fn is_integral(&self) -> bool {
        use LogicalTypeId as L;
        matches!(
            self.id,
            L::TinyInt
                | L::SmallInt
                | L::Integer
                | L::BigInt
                | L::HugeInt
                | L::UTinyInt
                | L::USmallInt
                | L::UInteger
                | L::UBigInt
                | L::UHugeInt
        )
    }

    /// Whether this is a LIST, MAP, STRUCT, TUPLE, UNION, ARRAY or VARIANT.
    pub const fn is_nested(&self) -> bool {
        use LogicalTypeId as L;
        matches!(
            self.id,
            L::List | L::Map | L::Struct | L::Tuple | L::Union | L::Array | L::Variant
        )
    }
}

/// Whether a struct's members all lack names: such a struct is a TUPLE
/// (`StructType::AllUnnamed`; an empty struct is not).
pub fn all_unnamed(children: &[(ByteString, LogicalType)]) -> bool {
    !children.is_empty() && children.iter().all(|(name, _)| name.is_empty())
}

/// Whether `info` is a STRING or GENERIC info, whose contents do not take part in equality
/// (`ExtraTypeInfo::Equals`).
fn info_without_contents(info: &ExtraTypeInfo) -> bool {
    matches!(info.kind, TypeInfo::String(_) | TypeInfo::Generic)
}

impl PartialEq for LogicalType {
    /// `LogicalType::operator==` and `EqualTypeInfo`.
    fn eq(&self, other: &Self) -> bool {
        if self.id != other.id {
            return false;
        }
        match (self.extra_info(), other.extra_info()) {
            (None, None) => true,
            (Some(info), None) | (None, Some(info)) => {
                info_without_contents(info) && info.alias.is_empty() && info.extension_info.is_none()
            }
            (Some(left), Some(right)) => {
                if left.alias != right.alias || left.extension_info != right.extension_info {
                    return false;
                }
                if info_without_contents(left) {
                    return true;
                }
                left.kind == right.kind
            }
        }
    }
}

impl Eq for LogicalType {}

impl std::hash::Hash for LogicalType {
    /// Consistent with [`PartialEq`]: the contents of STRING and GENERIC infos are skipped.
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.id.hash(state);
        match self.extra_info() {
            None => "".hash(state),
            Some(info) => {
                info.alias.hash(state);
                if !info_without_contents(info) {
                    info.kind.hash(state);
                }
            }
        }
    }
}

impl Default for LogicalType {
    /// `INVALID`, like DuckDB's default-constructed `LogicalType`.
    fn default() -> Self {
        Self::INVALID
    }
}

impl fmt::Debug for LogicalType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl LogicalType {
    /// DuckDB's `LogicalType::ToString`.
    fn write_type_bytes(&self, f: &mut ByteString) -> fmt::Result {
        use LogicalTypeId as L;
        if let Some(alias) = self.alias() {
            return f.write_bytes(alias);
        }
        let write_fields = |f: &mut ByteString, fields: &[(ByteString, Self)], named: bool| {
            for (i, (name, ty)) in fields.iter().enumerate() {
                if i > 0 {
                    f.write_bytes(", ")?;
                }
                if named {
                    write!(f, "{} ", sql_identifier(name))?;
                }
                write!(f, "{ty}")?;
            }
            f.write_bytes(")")
        };
        match (self.id, self.info()) {
            (L::Decimal, Some(TypeInfo::Decimal(info))) if info.width > 0 => {
                write!(f, "DECIMAL({},{})", info.width, info.scale)
            }
            (L::List, Some(TypeInfo::List(info))) => write!(f, "{}[]", info.child_type),
            (L::Map, Some(_)) => match self.map_key_value() {
                Some((key, value)) => write!(f, "MAP({key}, {value})"),
                None => f.write_bytes("MAP"),
            },
            (L::Array, Some(TypeInfo::Array(info))) if info.size == 0 => {
                write!(f, "{}[ANY]", info.child_type)
            }
            (L::Array, Some(TypeInfo::Array(info))) => write!(f, "{}[{}]", info.child_type, info.size),
            (L::Struct | L::Tuple, Some(TypeInfo::Struct(info))) if !info.child_types.is_empty() => {
                let tuple = self.id == L::Tuple;
                f.write_bytes(if tuple { "TUPLE(" } else { "STRUCT(" })?;
                write_fields(f, &info.child_types, !tuple)
            }
            (L::Union, Some(TypeInfo::Struct(info))) => {
                f.write_bytes("UNION(")?;
                write_fields(f, info.child_types.get(1..).unwrap_or_default(), true)
            }
            (L::Enum, Some(TypeInfo::Enum(info))) => {
                f.write_bytes("ENUM(")?;
                for (i, value) in info.values.iter().enumerate() {
                    if i > 0 {
                        f.write_bytes(", ")?;
                    }
                    f.write_bytes(crate::identifier::write_quoted_bytes(value, b'\''))?;
                }
                f.write_bytes(")")
            }
            (L::Template, Some(TypeInfo::Template(info))) => f.write_bytes(&info.name),
            (L::Template, None) => f.write_bytes("T"),
            // `AggregateStateType::GetTypeName`.
            (L::LegacyAggregateState, Some(TypeInfo::AggregateState(info))) => {
                write!(f, "AGGREGATE_STATE<{}(", info.function_name)?;
                for (i, argument) in info.bound_argument_types.iter().enumerate() {
                    if i > 0 {
                        f.write_bytes(", ")?;
                    }
                    write!(f, "{argument}")?;
                }
                write!(f, ")::{}>", info.return_type)
            }
            (L::LegacyAggregateState, None) => f.write_bytes("AGGREGATE_STATE<?>"),
            (L::Geometry, Some(TypeInfo::Geo(info))) if !info.crs.definition.is_empty() => {
                write!(f, "GEOMETRY({})", write_quoted(&info.crs.definition, '\''))
            }
            (id, _) => f.write_bytes(type_id_name(id)),
        }
    }
}

trait TypeByteWriter {
    fn write_bytes(&mut self, bytes: impl AsRef<[u8]>) -> fmt::Result;
}
impl TypeByteWriter for ByteString {
    fn write_bytes(&mut self, bytes: impl AsRef<[u8]>) -> fmt::Result {
        self.push_bytes(bytes);
        Ok(())
    }
}
impl LogicalType {
    pub fn to_bytes(&self) -> ByteString {
        let mut out = ByteString::new();
        let _ = self.write_type_bytes(&mut out);
        out
    }
}
impl roastedduck_common::byte_format::NativeByteFormat for LogicalType {
    fn append_native_bytes(&self, output: &mut ByteString) {
        let _ = self.write_type_bytes(output);
    }
}
impl fmt::Display for LogicalType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // A name read from a file can be any bytes: shown lossily rather than failing (a
        // `Display` error makes `to_string` and `format!` panic). Byte-exact text comes
        // from `to_bytes`.
        let bytes = self.to_bytes();
        f.write_str(&String::from_utf8_lossy(bytes.as_bytes()))
    }
}

/// DuckDB's `EnumUtil::ToString(LogicalTypeId)` as used by `LogicalType::ToString`.
pub(crate) const fn type_id_name(id: LogicalTypeId) -> &'static str {
    match id {
        LogicalTypeId::SqlNull => "\"NULL\"",
        other => other.name(),
    }
}
