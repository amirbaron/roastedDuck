//! Binding builtin type names without a catalog (DuckDB's `UnboundType::TryDefaultBind`
//! and `DefaultTypeGenerator`'s table of builtin types and their bind functions).
//!
//! The binder resolves user-defined types through the catalog; this covers the names
//! every database knows. Serialization uses it too: when targeting versions before
//! v1.5, DuckDB writes an unbound builtin type as the bound type.

use roastedduck_common::{ByteString, Error, Result};

use super::{TypeParameter, TypeParameterValue, UnboundTypeInfo};
use crate::{EnumTypeInfo, LogicalType, LogicalTypeId, TypeInfo, Value};

/// The widest DECIMAL (`Decimal::MAX_WIDTH_DECIMAL`).
const MAX_DECIMAL_WIDTH: u8 = 38;
/// The largest fixed-size ARRAY (`ArrayType::MAX_ARRAY_SIZE`).
const MAX_ARRAY_SIZE: i64 = 100_000;
/// The most members a UNION may have (`UnionType::MAX_UNION_MEMBERS`).
const MAX_UNION_MEMBERS: usize = crate::LogicalType::MAX_UNION_MEMBERS;

/// A type modifier with nested types bound (DuckDB's `TypeArgument`).
struct TypeArgument {
    /// The parameter's name: its alias (`ParsedExpression::GetAlias`), empty without one.
    name: ByteString,
    value: Value,
}

impl TypeArgument {
    fn type_value(&self) -> Option<&LogicalType> {
        self.value.as_type()
    }
}

/// Registers the constructors of a parameterised type (`constructor_registration_t`).
type Registration = fn() -> Vec<Constructor>;

/// DuckDB's `BUILTIN_TYPES`: name, type id, and the constructors accepting the type's
/// modifiers (none for a type without modifiers).
const BUILTIN_TYPES: &[(&str, LogicalTypeId, Option<Registration>)] = &[
    ("decimal", LogicalTypeId::Decimal, Some(decimal_constructors)),
    ("dec", LogicalTypeId::Decimal, Some(decimal_constructors)),
    ("numeric", LogicalTypeId::Decimal, Some(decimal_constructors)),
    ("time", LogicalTypeId::Time, None),
    ("time_ns", LogicalTypeId::TimeNs, None),
    ("date", LogicalTypeId::Date, None),
    ("timestamp", LogicalTypeId::Timestamp, Some(timestamp_constructors)),
    ("datetime", LogicalTypeId::Timestamp, Some(timestamp_constructors)),
    ("timestamp_us", LogicalTypeId::Timestamp, None),
    ("timestamp_ms", LogicalTypeId::TimestampMs, None),
    ("timestamp_ns", LogicalTypeId::TimestampNs, None),
    ("timestamp_s", LogicalTypeId::TimestampSec, None),
    ("timestamptz", LogicalTypeId::TimestampTz, None),
    ("timestamp with time zone", LogicalTypeId::TimestampTz, None),
    ("timestamptz_ns", LogicalTypeId::TimestampTzNs, None),
    ("timetz", LogicalTypeId::TimeTz, None),
    ("time with time zone", LogicalTypeId::TimeTz, None),
    ("interval", LogicalTypeId::Interval, Some(interval_constructors)),
    ("varchar", LogicalTypeId::Varchar, Some(varchar_constructors)),
    ("bpchar", LogicalTypeId::Varchar, Some(varchar_constructors)),
    ("string", LogicalTypeId::Varchar, Some(varchar_constructors)),
    ("char", LogicalTypeId::Varchar, Some(varchar_constructors)),
    ("nvarchar", LogicalTypeId::Varchar, Some(varchar_constructors)),
    ("text", LogicalTypeId::Varchar, Some(varchar_constructors)),
    ("blob", LogicalTypeId::Blob, None),
    ("bytea", LogicalTypeId::Blob, None),
    ("varbinary", LogicalTypeId::Blob, None),
    ("binary", LogicalTypeId::Blob, None),
    ("hugeint", LogicalTypeId::HugeInt, None),
    ("int128", LogicalTypeId::HugeInt, None),
    ("uhugeint", LogicalTypeId::UHugeInt, None),
    ("uint128", LogicalTypeId::UHugeInt, None),
    ("bigint", LogicalTypeId::BigInt, None),
    ("oid", LogicalTypeId::BigInt, None),
    ("long", LogicalTypeId::BigInt, None),
    ("int8", LogicalTypeId::BigInt, None),
    ("int64", LogicalTypeId::BigInt, None),
    ("ubigint", LogicalTypeId::UBigInt, None),
    ("uint64", LogicalTypeId::UBigInt, None),
    ("integer", LogicalTypeId::Integer, None),
    ("int", LogicalTypeId::Integer, None),
    ("int4", LogicalTypeId::Integer, None),
    ("signed", LogicalTypeId::Integer, None),
    ("integral", LogicalTypeId::Integer, None),
    ("int32", LogicalTypeId::Integer, None),
    ("uinteger", LogicalTypeId::UInteger, None),
    ("uint32", LogicalTypeId::UInteger, None),
    ("smallint", LogicalTypeId::SmallInt, None),
    ("int2", LogicalTypeId::SmallInt, None),
    ("short", LogicalTypeId::SmallInt, None),
    ("int16", LogicalTypeId::SmallInt, None),
    ("usmallint", LogicalTypeId::USmallInt, None),
    ("uint16", LogicalTypeId::USmallInt, None),
    ("tinyint", LogicalTypeId::TinyInt, None),
    ("int1", LogicalTypeId::TinyInt, None),
    ("utinyint", LogicalTypeId::UTinyInt, None),
    ("uint8", LogicalTypeId::UTinyInt, None),
    ("struct", LogicalTypeId::Struct, Some(struct_constructors)),
    ("row", LogicalTypeId::Struct, Some(struct_constructors)),
    ("tuple", LogicalTypeId::Tuple, Some(tuple_constructors)),
    ("list", LogicalTypeId::List, Some(list_constructors)),
    ("array", LogicalTypeId::Array, Some(array_constructors)),
    ("map", LogicalTypeId::Map, Some(map_constructors)),
    ("union", LogicalTypeId::Union, Some(union_constructors)),
    ("bit", LogicalTypeId::Bit, Some(bit_constructors)),
    ("bitstring", LogicalTypeId::Bit, Some(bit_constructors)),
    ("variant", LogicalTypeId::Variant, Some(variant_constructors)),
    ("bignum", LogicalTypeId::Bignum, None),
    ("varint", LogicalTypeId::Bignum, None),
    ("boolean", LogicalTypeId::Boolean, None),
    ("bool", LogicalTypeId::Boolean, None),
    ("logical", LogicalTypeId::Boolean, None),
    ("uuid", LogicalTypeId::Uuid, None),
    ("guid", LogicalTypeId::Uuid, None),
    ("enum", LogicalTypeId::Enum, Some(enum_constructors)),
    ("null", LogicalTypeId::SqlNull, None),
    ("float", LogicalTypeId::Float, Some(float_constructors)),
    ("real", LogicalTypeId::Float, None),
    ("float4", LogicalTypeId::Float, None),
    ("double", LogicalTypeId::Double, None),
    ("float8", LogicalTypeId::Double, None),
    ("geometry", LogicalTypeId::Geometry, Some(geometry_constructors)),
    ("type", LogicalTypeId::Type, None),
];

/// The id of the builtin type called `name`, compared case-insensitively (DuckDB's
/// `DefaultTypeGenerator::GetDefaultType`); `None` for user-defined names.
pub fn builtin_type_id(name: impl AsRef<[u8]>) -> Option<LogicalTypeId> {
    BUILTIN_TYPES
        .iter()
        .find(|(builtin, _, _)| builtin.as_bytes().eq_ignore_ascii_case(name.as_ref()))
        .map(|&(_, id, _)| id)
}

/// The names of the builtin types, lowercase (DuckDB's `DefaultTypeGenerator::GetDefaultEntries`).
pub fn builtin_type_names() -> impl Iterator<Item = &'static str> {
    BUILTIN_TYPES.iter().map(|&(name, _, _)| name)
}

/// Whether the default type catalog entry has a modifier-binding callback.
/// A known type without one rejects modifiers before their expressions are bound.
pub fn builtin_type_has_bind_function(name: impl AsRef<[u8]>) -> Option<bool> {
    BUILTIN_TYPES
        .iter()
        .find(|(builtin, _, _)| builtin.as_bytes().eq_ignore_ascii_case(name.as_ref()))
        .map(|&(_, _, bind)| bind.is_some())
}

impl UnboundTypeInfo {
    /// Binds this type, and the types among its parameters, where they name builtin types
    /// (DuckDB's `TryDefaultBindTypeExpression`, which names the modifiers by their
    /// aliases). A name that is not builtin stays an UNBOUND type; invalid modifiers are
    /// DuckDB's binder errors.
    pub fn default_bind(&self) -> Result<LogicalType> {
        self.bind_with_parameter_aliases()
    }

    /// Binds parameters with their aliases, as catalog type binding and `make_type` do.
    pub fn bind_with_parameter_aliases(&self) -> Result<LogicalType> {
        let arguments = self
            .parameters
            .iter()
            .map(TypeParameter::bind_argument)
            .collect::<Result<Vec<_>>>()?;
        let Some(&(_, id, bind)) = BUILTIN_TYPES
            .iter()
            .find(|(name, _, _)| name.as_bytes().eq_ignore_ascii_case(&self.name))
        else {
            return Ok(LogicalType::with_info(
                LogicalTypeId::Unbound,
                TypeInfo::Unbound(self.clone()),
            ));
        };
        match bind {
            Some(register) => bind_constructors(&self.name, &register(), &arguments),
            None if arguments.is_empty() => Ok(LogicalType::simple(id)),
            None => Err(Error::binder(roastedduck_common::byte_format!(
                "Type \"{}\" does not take any type parameters",
                self.name
            ))),
        }
    }
}

impl TypeParameter {
    fn bind_argument(&self) -> Result<TypeArgument> {
        let value = match &self.value {
            TypeParameterValue::Type(ty) => Value::type_value(ty.bind_with_parameter_aliases()?),
            TypeParameterValue::Constant(value) => value.clone(),
        };
        Ok(TypeArgument {
            name: self.name.clone(),
            value,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Type constructors (DuckDB 2.0.1's `TypeConstructor`, `TypeConstructorSet::Bind` and the
// registrations of `default_types.cpp`)
// ---------------------------------------------------------------------------------------------

/// A declared parameter of a type constructor.
struct Parameter {
    name: &'static str,
    ty: LogicalType,
    default: Option<Value>,
}

/// One way to write a parameterised type (`TypeConstructor`): its signature and bind.
struct Constructor {
    parameters: Vec<Parameter>,
    /// The type of extra positional modifiers (`*args`), if accepted.
    args: Option<LogicalType>,
    /// The type of extra named modifiers (`**kwargs`), if accepted.
    kwargs: Option<LogicalType>,
    bind: fn(&[TypeArgument]) -> Result<LogicalType>,
}

impl Constructor {
    fn new(bind: fn(&[TypeArgument]) -> Result<LogicalType>) -> Self {
        Self {
            parameters: Vec::new(),
            args: None,
            kwargs: None,
            bind,
        }
    }

    fn parameter(mut self, name: &'static str, ty: LogicalType) -> Self {
        self.parameters.push(Parameter { name, ty, default: None });
        self
    }

    fn parameter_with_default(mut self, name: &'static str, ty: LogicalType, default: Value) -> Self {
        self.parameters.push(Parameter {
            name,
            ty,
            default: Some(default),
        });
        self
    }

    fn args(mut self, ty: LogicalType) -> Self {
        self.args = Some(ty);
        self
    }

    fn kwargs(mut self, ty: LogicalType) -> Self {
        self.kwargs = Some(ty);
        self
    }

    fn parameter_index(&self, name: &[u8]) -> Option<usize> {
        self.parameters
            .iter()
            .position(|parameter| parameter.name.as_bytes().eq_ignore_ascii_case(name))
    }

    /// `FunctionOverloads::Cost`: the cost of binding the modifiers, `None` if they do not
    /// fit.
    fn cost(&self, positional: &[LogicalType], named: &[(&[u8], LogicalType)]) -> Option<i64> {
        // Every parameter without a default has to be filled, by position or by name.
        for (index, parameter) in self.parameters.iter().enumerate() {
            if parameter.default.is_some() || index < positional.len() {
                continue;
            }
            if !named
                .iter()
                .any(|(name, _)| parameter.name.as_bytes().eq_ignore_ascii_case(name))
            {
                return None;
            }
        }
        if self.args.is_none()
            && self.kwargs.is_none()
            && positional.len() + named.len() > self.parameters.len()
        {
            return None;
        }
        if positional.len() > self.parameters.len() && self.args.is_none() {
            return None;
        }
        let mut cost = 0;
        for (index, ty) in positional.iter().enumerate() {
            let target = match self.parameters.get(index) {
                Some(parameter) => &parameter.ty,
                None => self.args.as_ref()?,
            };
            cost += cast_cost(ty, target)?;
        }
        for (name, ty) in named {
            match self.parameter_index(name) {
                None => cost += cast_cost(ty, self.kwargs.as_ref()?)?,
                // Already filled by position: reported when the modifiers are normalized.
                Some(index) if index < positional.len() => {}
                Some(index) => cost += cast_cost(ty, &self.parameters[index].ty)?,
            }
        }
        Some(cost)
    }

    /// `ConstructorToString`: `MAP(key TYPE, value TYPE)`.
    fn to_display(&self, type_name: &[u8]) -> String {
        let mut parts: Vec<String> = self
            .parameters
            .iter()
            .map(|parameter| {
                let mut part = format!("{} {}", parameter.name, parameter.ty);
                if let Some(default) = &parameter.default {
                    use std::fmt::Write as _;
                    let _ = write!(part, " := {}", default.to_varchar().unwrap_or_default());
                }
                part
            })
            .collect();
        if let Some(args) = &self.args {
            parts.push(format!("{args}..."));
        }
        if let Some(kwargs) = &self.kwargs {
            parts.push(format!("kwargs := {kwargs}..."));
        }
        format!("{}({})", String::from_utf8_lossy(type_name), parts.join(", "))
    }
}

/// The implicit cast cost of a modifier to a parameter type (DuckDB's `CastRules` without a
/// connection).
fn cast_cost(source: &LogicalType, target: &LogicalType) -> Option<i64> {
    if target.id() == LogicalTypeId::Any {
        return Some(0);
    }
    let cost = crate::cast_rules::implicit_cast_cost(source, target);
    (cost >= 0).then_some(cost)
}

/// `MatchType`: integer modifiers match as integer literals (so `DECIMAL(10)` fits a UTINYINT
/// parameter); strings are not literals here.
fn match_type(value: &Value) -> LogicalType {
    let ty = value.logical_type();
    if ty.is_integral() && !value.is_null() {
        return LogicalType::integer_literal(value.clone());
    }
    ty.clone()
}

/// `ArgumentsToString`: `(VARCHAR, name := INTEGER)`.
fn arguments_to_string(arguments: &[TypeArgument]) -> String {
    let parts: Vec<String> = arguments
        .iter()
        .map(|argument| {
            let name = if argument.name.is_empty() {
                String::new()
            } else {
                format!("{} := ", String::from_utf8_lossy(argument.name.as_bytes()))
            };
            format!("{name}{}", argument.value.logical_type())
        })
        .collect();
    format!("({})", parts.join(", "))
}

fn candidate_list(type_name: &[u8], constructors: &[&Constructor]) -> String {
    let mut result = String::from("\n\tCandidate definitions:");
    for constructor in constructors {
        result.push_str("\n\t");
        result.push_str(&constructor.to_display(type_name));
    }
    result
}

/// A quoted name in a binder error (an `Identifier`'s formatting).
fn quoted(name: &[u8]) -> String {
    format!("\"{}\"", String::from_utf8_lossy(name))
}

/// `CastArgument`: a modifier as the type its parameter declares.
fn cast_argument(type_name: &[u8], argument_name: &str, value: &Value, target: &LogicalType) -> Result<Value> {
    if value.is_null() {
        return Err(Error::binder(format!(
            "Type parameter {argument_name} for type {} cannot be NULL",
            quoted(type_name)
        )));
    }
    if target.id() == LogicalTypeId::Any || value.logical_type() == target {
        return Ok(value.clone());
    }
    // Overload selection admitted only implicit casts: between integers, or to their own
    // type.
    if let Some(cast) = value.as_i128().and_then(|integer| integer_as(target, integer)) {
        return Ok(cast);
    }
    Err(Error::binder(format!(
        "Type parameter {argument_name} for type {} must be of type {target}, but {} could not be converted",
        quoted(type_name),
        value.to_varchar().unwrap_or_default()
    )))
}

/// An integer modifier as the integer parameter type `target`, if it fits.
fn integer_as(target: &LogicalType, value: i128) -> Option<Value> {
    let (min, max): (i128, i128) = match target.id() {
        LogicalTypeId::UTinyInt => (0, u8::MAX.into()),
        LogicalTypeId::BigInt => (i64::MIN.into(), i64::MAX.into()),
        _ => return None,
    };
    (min..=max)
        .contains(&value)
        .then(|| Value::from_i64_as(target, value as i64))
}

/// `NormalizeArguments`: the modifiers in the constructor's parameter order, with defaults,
/// cast to the declared types; extra modifiers follow in call order.
fn normalize_arguments(
    type_name: &[u8],
    constructor: &Constructor,
    arguments: &[TypeArgument],
) -> Result<Vec<TypeArgument>> {
    let parameter_count = constructor.parameters.len();
    let mut slots: Vec<Option<&TypeArgument>> = vec![None; parameter_count];
    let mut extra: Vec<(usize, &TypeArgument)> = Vec::new();
    let mut positional = 0;
    for (index, argument) in arguments.iter().enumerate() {
        if !argument.name.is_empty() {
            continue;
        }
        if positional < parameter_count {
            slots[positional] = Some(argument);
        } else {
            extra.push((index, argument));
        }
        positional += 1;
    }
    let mut seen: Vec<Vec<u8>> = Vec::new();
    for (index, argument) in arguments.iter().enumerate() {
        if argument.name.is_empty() {
            continue;
        }
        let lowered = argument.name.as_bytes().to_ascii_lowercase();
        if seen.contains(&lowered) {
            return Err(Error::binder(format!(
                "Duplicate type parameter {} for type {}",
                String::from_utf8_lossy(argument.name.as_bytes()),
                quoted(type_name)
            )));
        }
        seen.push(lowered);
        match constructor.parameter_index(argument.name.as_bytes()) {
            // Not a declared parameter: a named extra modifier.
            None => extra.push((index, argument)),
            Some(slot) => {
                if slots[slot].is_some() {
                    return Err(Error::binder(format!(
                        "Type parameter {} for type {} was provided both by position and by name",
                        quoted(constructor.parameters[slot].name.as_bytes()),
                        quoted(type_name)
                    )));
                }
                slots[slot] = Some(argument);
            }
        }
    }
    let mut result = Vec::with_capacity(arguments.len().max(parameter_count));
    for (parameter, supplied) in constructor.parameters.iter().zip(slots) {
        let value = match (supplied, &parameter.default) {
            (Some(argument), _) => &argument.value,
            (None, Some(default)) => default,
            (None, None) => {
                return Err(Error::binder(format!(
                    "Missing type parameter {} for type {}",
                    quoted(parameter.name.as_bytes()),
                    quoted(type_name)
                )));
            }
        };
        let argument_name = quoted(parameter.name.as_bytes());
        result.push(TypeArgument {
            name: parameter.name.into(),
            value: cast_argument(type_name, &argument_name, value, &parameter.ty)?,
        });
    }
    for (index, argument) in extra {
        // A named modifier is received by `**kwargs`, an unnamed one by `*args`.
        let (argument_name, target) = if argument.name.is_empty() {
            (format!("{}", index + 1), constructor.args.as_ref())
        } else {
            (quoted(argument.name.as_bytes()), constructor.kwargs.as_ref())
        };
        let target = target.cloned().unwrap_or(LogicalType::ANY);
        result.push(TypeArgument {
            name: argument.name.clone(),
            value: cast_argument(type_name, &argument_name, &argument.value, &target)?,
        });
    }
    Ok(result)
}

/// `TypeConstructorSet::Bind`: chooses the constructor the modifiers fit, by the cost of
/// their implicit casts, and binds it.
fn bind_constructors(type_name: &[u8], constructors: &[Constructor], arguments: &[TypeArgument]) -> Result<LogicalType> {
    let mut positional = Vec::new();
    let mut named: Vec<(&[u8], LogicalType)> = Vec::new();
    for argument in arguments {
        if !argument.name.is_empty() {
            named.push((argument.name.as_bytes(), match_type(&argument.value)));
        } else if named.is_empty() {
            positional.push(match_type(&argument.value));
        } else {
            return Err(Error::binder(format!(
                "Type parameter {} for type {} cannot follow a named type parameter",
                argument.value.to_varchar().unwrap_or_default(),
                quoted(type_name)
            )));
        }
    }
    let mut lowest = i64::MAX;
    let mut candidates: Vec<&Constructor> = Vec::new();
    for constructor in constructors {
        let Some(cost) = constructor.cost(&positional, &named) else {
            continue;
        };
        if cost < lowest {
            lowest = cost;
            candidates.clear();
        }
        if cost == lowest {
            candidates.push(constructor);
        }
    }
    let all: Vec<&Constructor> = constructors.iter().collect();
    match candidates.as_slice() {
        [] if arguments.is_empty() => Err(Error::binder(format!(
            "Type {} requires type parameters{}",
            quoted(type_name),
            candidate_list(type_name, &all)
        ))),
        [] => Err(Error::binder(format!(
            "Type {} does not accept type parameters {}{}",
            quoted(type_name),
            arguments_to_string(arguments),
            candidate_list(type_name, &all)
        ))),
        [constructor] => {
            let modifiers = normalize_arguments(type_name, constructor, arguments)?;
            (constructor.bind)(&modifiers)
        }
        _ => Err(Error::binder(format!(
            "Could not choose a definition of type {} for the type parameters {}. In order to select one, \
             please add explicit type casts.{}",
            quoted(type_name),
            arguments_to_string(arguments),
            candidate_list(type_name, &candidates)
        ))),
    }
}

fn type_modifier(argument: &TypeArgument) -> Result<LogicalType> {
    argument
        .type_value()
        .cloned()
        .ok_or_else(|| Error::internal("type modifier is not a type"))
}

fn modifier_u8(argument: &TypeArgument) -> u8 {
    argument
        .value
        .as_i128()
        .and_then(|value| u8::try_from(value).ok())
        .unwrap_or_default()
}

fn modifier_i64(argument: &TypeArgument) -> i64 {
    argument
        .value
        .as_i128()
        .and_then(|value| i64::try_from(value).ok())
        .unwrap_or_default()
}

/// `RegisterFloatConstructors`: `FLOAT(precision)` is a FLOAT up to 24 bits of precision,
/// a DOUBLE up to 53.
fn float_constructors() -> Vec<Constructor> {
    vec![
        Constructor::new(|_| Ok(LogicalType::FLOAT)),
        Constructor::new(|modifiers| match modifier_i64(&modifiers[0]) {
            ..1 => Err(Error::binder("precision for type float must be at least 1 bit")),
            1..=24 => Ok(LogicalType::FLOAT),
            25..=53 => Ok(LogicalType::DOUBLE),
            _ => Err(Error::binder(
                "precision for type float must be less than 54 bits",
            )),
        })
        .parameter("precision", LogicalType::BIGINT),
    ]
}

/// `RegisterDecimalConstructors`.
fn decimal_constructors() -> Vec<Constructor> {
    vec![
        Constructor::new(|_| Ok(LogicalType::decimal(18, 3))),
        Constructor::new(|modifiers| {
            let (width, scale) = (modifier_u8(&modifiers[0]), modifier_u8(&modifiers[1]));
            if !(1..=MAX_DECIMAL_WIDTH).contains(&width) {
                return Err(Error::binder(format!(
                    "DECIMAL type width must be between 1 and {MAX_DECIMAL_WIDTH}"
                )));
            }
            if scale > width {
                return Err(Error::binder("DECIMAL type scale cannot be greater than width"));
            }
            Ok(LogicalType::decimal(width, scale))
        })
        .parameter("width", LogicalType::UTINYINT)
        .parameter_with_default("scale", LogicalType::UTINYINT, Value::from_i64_as(&LogicalType::UTINYINT, 0)),
    ]
}

/// `RegisterTimestampConstructors`.
fn timestamp_constructors() -> Vec<Constructor> {
    vec![
        Constructor::new(|_| Ok(LogicalType::TIMESTAMP)),
        Constructor::new(|modifiers| {
            Ok(match modifier_u8(&modifiers[0]) {
                0 => LogicalType::simple(LogicalTypeId::TimestampSec),
                1..=3 => LogicalType::simple(LogicalTypeId::TimestampMs),
                4..=6 => LogicalType::TIMESTAMP,
                7..=9 => LogicalType::simple(LogicalTypeId::TimestampNs),
                _ => {
                    return Err(Error::binder(
                        "TIMESTAMP only supports until nano-second precision (9)",
                    ));
                }
            })
        })
        .parameter("precision", LogicalType::UTINYINT),
    ]
}

/// `RegisterVarcharConstructors`: the length is accepted and ignored; a collation needs a
/// connection to check it.
fn varchar_constructors() -> Vec<Constructor> {
    vec![
        Constructor::new(|_| Ok(LogicalType::VARCHAR)),
        Constructor::new(|_| Ok(LogicalType::VARCHAR)).parameter("length", LogicalType::BIGINT),
        Constructor::new(|_| {
            Err(Error::binder(
                "Cannot bind varchar with collation without a connection",
            ))
        })
        .parameter("collation", LogicalType::VARCHAR),
    ]
}

/// `RegisterBitConstructors`: the length is accepted and ignored.
fn bit_constructors() -> Vec<Constructor> {
    vec![
        Constructor::new(|_| Ok(LogicalType::simple(LogicalTypeId::Bit))),
        Constructor::new(|_| Ok(LogicalType::simple(LogicalTypeId::Bit))).parameter("length", LogicalType::BIGINT),
    ]
}

/// `RegisterIntervalConstructors`: the leading field is accepted and ignored.
fn interval_constructors() -> Vec<Constructor> {
    vec![
        Constructor::new(|_| Ok(LogicalType::INTERVAL)),
        Constructor::new(|_| Ok(LogicalType::INTERVAL)).parameter("precision", LogicalType::UTINYINT),
    ]
}

/// `RegisterEnumConstructors`.
fn enum_constructors() -> Vec<Constructor> {
    vec![
        Constructor::new(|modifiers| {
            if modifiers.is_empty() {
                return Err(Error::binder("ENUM type requires at least one argument"));
            }
            let values = modifiers
                .iter()
                .map(|modifier| ByteString::from(modifier.value.as_bytes().unwrap_or_default()))
                .collect();
            Ok(LogicalType::with_info(
                LogicalTypeId::Enum,
                TypeInfo::Enum(EnumTypeInfo { values }),
            ))
        })
        .args(LogicalType::VARCHAR),
    ]
}

/// `RegisterListConstructors`.
fn list_constructors() -> Vec<Constructor> {
    vec![Constructor::new(|modifiers| Ok(LogicalType::list(type_modifier(&modifiers[0])?))).parameter("child", LogicalType::simple(LogicalTypeId::Type))]
}

/// `RegisterArrayConstructors`.
fn array_constructors() -> Vec<Constructor> {
    vec![
        Constructor::new(|modifiers| {
            let child = type_modifier(&modifiers[0])?;
            let size = modifier_i64(&modifiers[1]);
            if size < 1 {
                return Err(Error::binder("ARRAY type size must be at least 1"));
            }
            if size > MAX_ARRAY_SIZE {
                return Err(Error::binder(format!(
                    "ARRAY type size must be at most {MAX_ARRAY_SIZE}"
                )));
            }
            Ok(LogicalType::array(child, size as u32))
        })
        .parameter("child", LogicalType::simple(LogicalTypeId::Type))
        .parameter("size", LogicalType::BIGINT),
    ]
}

/// `RegisterStructConstructors`: the members are the named modifiers (none for the empty
/// STRUCT).
fn struct_constructors() -> Vec<Constructor> {
    vec![
        Constructor::new(|modifiers| {
            let children = modifiers
                .iter()
                .map(|modifier| Ok((modifier.name.clone(), type_modifier(modifier)?)))
                .collect::<Result<Vec<_>>>()?;
            Ok(LogicalType::struct_type(children))
        })
        .kwargs(LogicalType::simple(LogicalTypeId::Type)),
    ]
}

/// `RegisterTupleConstructors`: positional member types.
fn tuple_constructors() -> Vec<Constructor> {
    vec![
        Constructor::new(|modifiers| {
            let children = modifiers.iter().map(type_modifier).collect::<Result<Vec<_>>>()?;
            Ok(LogicalType::tuple(children))
        })
        .args(LogicalType::simple(LogicalTypeId::Type)),
    ]
}

/// `RegisterMapConstructors`.
fn map_constructors() -> Vec<Constructor> {
    vec![
        Constructor::new(|modifiers| {
            Ok(LogicalType::map(
                type_modifier(&modifiers[0])?,
                type_modifier(&modifiers[1])?,
            ))
        })
        .parameter("key", LogicalType::simple(LogicalTypeId::Type))
        .parameter("value", LogicalType::simple(LogicalTypeId::Type)),
    ]
}

/// `RegisterUnionConstructors`.
fn union_constructors() -> Vec<Constructor> {
    vec![
        Constructor::new(|modifiers| {
            if modifiers.is_empty() {
                return Err(Error::binder("UNION type requires at least one type modifier"));
            }
            if modifiers.len() > MAX_UNION_MEMBERS {
                return Err(Error::binder(format!(
                    "UNION type supports at most {MAX_UNION_MEMBERS} type modifiers"
                )));
            }
            let members = modifiers
                .iter()
                .map(|modifier| Ok((modifier.name.clone(), type_modifier(modifier)?)))
                .collect::<Result<Vec<_>>>()?;
            Ok(LogicalType::union_type(members))
        })
        .kwargs(LogicalType::simple(LogicalTypeId::Type)),
    ]
}

/// `RegisterVariantConstructors`: VARIANT always carries its type info.
fn variant_constructors() -> Vec<Constructor> {
    vec![Constructor::new(|_| Ok(LogicalType::variant()))]
}

/// `RegisterGeometryConstructors`: a coordinate system needs a connection to identify it.
fn geometry_constructors() -> Vec<Constructor> {
    vec![
        Constructor::new(|_| Ok(LogicalType::GEOMETRY)),
        Constructor::new(|_| {
            Err(Error::binder(
                "Cannot create GEOMETRY type with coordinate system without a connection",
            ))
        })
        .parameter("crs", LogicalType::VARCHAR),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unbound(name: &str, parameters: Vec<TypeParameter>) -> UnboundTypeInfo {
        UnboundTypeInfo {
            catalog: ByteString::new(),
            schema: crate::SchemaKey::default(),
            name: name.into(),
            parameters,
            query_location: None,
            query_location_length: 0,
        }
    }

    fn constant(value: Value) -> TypeParameter {
        TypeParameter {
            name: ByteString::new(),
            value: TypeParameterValue::Constant(value),
            query_location: None,
            query_location_length: 0,
        }
    }

    fn named_type(name: &str, ty: UnboundTypeInfo) -> TypeParameter {
        TypeParameter {
            name: name.into(),
            value: TypeParameterValue::Type(ty),
            query_location: None,
            query_location_length: 0,
        }
    }

    #[test]
    fn binds_builtin_types() {
        let bind = |ty: UnboundTypeInfo| ty.default_bind().unwrap();
        assert_eq!(bind(unbound("INTEGER", vec![])), LogicalType::INTEGER);
        assert_eq!(bind(unbound("int4", vec![])), LogicalType::INTEGER);
        assert_eq!(
            bind(unbound("DECIMAL", vec![constant(Value::integer(3))])),
            LogicalType::decimal(3, 0)
        );
        assert_eq!(
            bind(unbound(
                "NUMERIC",
                vec![constant(Value::integer(5)), constant(Value::integer(2))]
            )),
            LogicalType::decimal(5, 2)
        );
        assert_eq!(bind(unbound("decimal", vec![])), LogicalType::decimal(18, 3));
        assert_eq!(
            bind(unbound("TIMESTAMP", vec![constant(Value::integer(3))])).id(),
            LogicalTypeId::TimestampMs
        );
        assert_eq!(
            bind(unbound("VARCHAR", vec![constant(Value::integer(10))])),
            LogicalType::VARCHAR
        );
        assert_eq!(
            bind(unbound(
                "STRUCT",
                vec![named_type("a", unbound("INTEGER", vec![]))]
            )),
            LogicalType::struct_type(vec![("a".into(), LogicalType::INTEGER)])
        );
        assert_eq!(
            bind(unbound("list", vec![named_type("", unbound("VARCHAR", vec![]))])),
            LogicalType::list(LogicalType::VARCHAR)
        );
        // A user type stays unbound, also nested.
        let user = unbound("mytype", vec![]);
        assert_eq!(bind(user.clone()).id(), LogicalTypeId::Unbound);
        let list = bind(unbound("list", vec![named_type("", user)]));
        assert_eq!(
            list.child_type().map(LogicalType::id),
            Some(LogicalTypeId::Unbound)
        );
    }

    #[test]
    fn reports_duckdb_binder_errors() {
        let error = |ty: UnboundTypeInfo| ty.default_bind().unwrap_err().to_string();
        assert_eq!(
            error(unbound("DECIMAL", vec![constant(Value::integer(50))])),
            "Binder Error: DECIMAL type width must be between 1 and 38"
        );
        assert_eq!(
            error(unbound("DECIMAL", vec![constant(Value::integer(300))])),
            "Binder Error: Type \"DECIMAL\" does not accept type parameters (INTEGER)\n\tCandidate \
             definitions:\n\tDECIMAL()\n\tDECIMAL(width UTINYINT, scale UTINYINT := 0)"
        );
        assert_eq!(
            error(unbound("DECIMAL", vec![constant(Value::null(LogicalType::SQLNULL))])),
            "Binder Error: Type parameter \"width\" for type \"DECIMAL\" cannot be NULL"
        );
        assert_eq!(
            error(unbound("INTEGER", vec![constant(Value::integer(1))])),
            "Binder Error: Type \"INTEGER\" does not take any type parameters"
        );
    }
    #[test]
    fn catalog_binding_preserves_anonymous_and_native_parameter_aliases() {
        let mixed = unbound(
            "STRUCT",
            vec![
                named_type("", unbound("INTEGER", vec![])),
                named_type("b", unbound("VARCHAR", vec![])),
            ],
        );
        // `STRUCT` takes named members only (`**kwargs`).
        assert_eq!(
            mixed.bind_with_parameter_aliases().unwrap_err().raw_message(),
            "Type \"STRUCT\" does not accept type parameters (TYPE, b := TYPE)\n\tCandidate definitions:\n\t\
             STRUCT(kwargs := TYPE...)"
        );
        let mut named = mixed;
        named.parameters[0].name = b"field\xff".as_slice().into();
        assert_eq!(
            named.bind_with_parameter_aliases().unwrap(),
            LogicalType::struct_type(vec![
                (b"field\xff".as_slice().into(), LogicalType::INTEGER),
                ("b".into(), LogicalType::VARCHAR),
            ])
        );
    }
}
