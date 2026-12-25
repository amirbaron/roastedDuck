//! DuckDB 2.0's literals (`duckdb/parser/literal.hpp`, `src/parser/literal.cpp`) and the
//! parsed expressions built around them: `ConstantExpression`, which holds a [`Literal`]
//! as written in the query, and `ConstantExpression::FromValue` (`value_expression.cpp`),
//! which spells a value as the expression the parser would produce for it.

use std::fmt::Write as _;

use roastedduck_common::{ByteString, Error, Result};
use roastedduck_serde::{Deserializer, Serializer, StorageVersion};
use roastedduck_types::{
    LogicalType, LogicalTypeId, TypeInfo, TypeParameter, TypeParameterValue, UnboundTypeInfo, Value,
};

use crate::keyword::sql_string_bytes;
use crate::{
    CaseCheck, CaseExpression, CastExpression, CollateExpression, ExpressionType, FunctionArgument,
    FunctionExpression, Literal, LiteralKind, ParsedExpression, ParsedExpressionKind, QualifiedName,
    TypeExpression,
};

/// `Decimal::MAX_WIDTH_DECIMAL`.
const MAX_WIDTH_DECIMAL: usize = 38;

impl Literal {
    /// `Literal(kind, text)`.
    pub fn new(kind: LiteralKind, text: impl Into<ByteString>) -> Self {
        Self {
            kind,
            text: text.into(),
        }
    }

    /// `NULL`.
    pub const fn null() -> Self {
        Self {
            kind: LiteralKind::NullLiteral,
            text: ByteString::new(),
        }
    }

    /// `TRUE` / `FALSE`.
    pub fn boolean(value: bool) -> Self {
        Self::new(LiteralKind::Boolean, if value { "true" } else { "false" })
    }

    /// An integer literal.
    pub fn integer(value: i64) -> Self {
        Self::new(LiteralKind::Integer, value.to_string())
    }

    /// `Literal::Number`: INTEGER unless the text has a `.` or an exponent.
    pub fn number(text: impl Into<ByteString>) -> Self {
        let text = text.into();
        let numeric = text.iter().any(|&c| matches!(c, b'.' | b'e' | b'E'));
        Self::new(
            if numeric {
                LiteralKind::Numeric
            } else {
                LiteralKind::Integer
            },
            text,
        )
    }

    /// A string literal (its decoded text).
    pub fn string(text: impl Into<ByteString>) -> Self {
        Self::new(LiteralKind::String, text)
    }

    /// `X'..'`: an even number of hex digits.
    pub fn hex(text: impl Into<ByteString>) -> Result<Self> {
        let text = text.into();
        if text.len() % 2 != 0 {
            return Err(Error::parser(
                "Hex string literal must have an even number of hex digits",
            ));
        }
        if let Some(&c) = text.iter().find(|c| !c.is_ascii_hexdigit()) {
            return Err(Error::parser(format!(
                "Hex string literal contains a non-hexadecimal character '{}'",
                c as char
            )));
        }
        Ok(Self::new(LiteralKind::Hex, text))
    }

    /// `B'..'`: binary digits.
    pub fn bit(text: impl Into<ByteString>) -> Result<Self> {
        let text = text.into();
        if let Some(&c) = text.iter().find(|&&c| c != b'0' && c != b'1') {
            return Err(Error::parser(format!(
                "Bit string literal contains a non-binary character '{}'",
                c as char
            )));
        }
        Ok(Self::new(LiteralKind::Bit, text))
    }

    /// `Literal::Pointer`: an address supplied by the host program (never parsed).
    pub fn pointer(address: u64) -> Self {
        Self::new(LiteralKind::Pointer, format!("0x{address:x}"))
    }

    /// `IsNumeric`.
    pub fn is_numeric(&self) -> bool {
        matches!(self.kind, LiteralKind::Integer | LiteralKind::Numeric)
    }

    /// `IsNull`.
    pub fn is_null(&self) -> bool {
        self.kind == LiteralKind::NullLiteral
    }

    /// `TryGetInt64`: the value of an INTEGER literal that fits a BIGINT.
    pub fn try_get_i64(&self) -> Option<i64> {
        if self.kind != LiteralKind::Integer {
            return None;
        }
        parse_integer(&self.text).and_then(|v| i64::try_from(v).ok())
    }

    /// `Negate`: toggles the leading `-` of a number.
    #[must_use]
    pub fn negate(&self) -> Self {
        let text = if let Some(rest) = self.text.as_bytes().strip_prefix(b"-") {
            ByteString::from(rest)
        } else {
            let mut text = b"-".to_vec();
            text.extend_from_slice(&self.text);
            ByteString::from(text)
        };
        Self::new(self.kind, text)
    }

    /// `ToValue`: the value the binder gives the literal.
    pub fn to_value(&self) -> Result<Value> {
        match self.kind {
            LiteralKind::NullLiteral => Ok(Value::default()),
            LiteralKind::Boolean => Ok(Value::boolean(self.text.as_bytes() == b"true")),
            LiteralKind::Integer | LiteralKind::Numeric => number_to_value(&self.text),
            LiteralKind::String => Value::try_varchar(&self.text),
            LiteralKind::Hex => {
                let bytes: Vec<u8> = self
                    .text
                    .chunks(2)
                    .filter(|pair| pair.len() == 2)
                    .map(|pair| (hex_digit(pair[0]) << 4) | hex_digit(pair[1]))
                    .collect();
                Ok(Value::blob(&bytes))
            }
            LiteralKind::Bit => {
                let mut bits = Vec::new();
                roastedduck_types::bit::parse_text(&self.text, &mut bits)
                    .map_err(|e| Error::conversion(String::from_utf8_lossy(&e).into_owned()))?;
                Ok(Value::bytes(LogicalType::BIT, &bits))
            }
            LiteralKind::Pointer => {
                let text = self.text.to_str().unwrap_or_default();
                let digits = text.trim_start_matches("0x").trim_start_matches("0X");
                let address = u64::from_str_radix(digits, 16)
                    .map_err(|_| Error::conversion(format!("Could not convert \"{text}\" to POINTER")))?;
                Ok(Value::ubigint(address).reinterpret(LogicalType::POINTER))
            }
            LiteralKind::Invalid => Err(Error::internal("Cannot convert an invalid literal to a value")),
        }
    }

    /// `ToString`: SQL that parses back to the same literal.
    pub fn to_sql(&self) -> ByteString {
        match self.kind {
            LiteralKind::NullLiteral => ByteString::from("NULL"),
            LiteralKind::Boolean
            | LiteralKind::Integer
            | LiteralKind::Numeric
            | LiteralKind::Pointer
            | LiteralKind::Invalid => self.text.clone(),
            LiteralKind::String => sql_string_bytes(&self.text),
            LiteralKind::Hex => {
                let mut text = b"X'".to_vec();
                text.extend_from_slice(&self.text);
                text.push(b'\'');
                ByteString::from(text)
            }
            LiteralKind::Bit => {
                let mut text = b"B'".to_vec();
                text.extend_from_slice(&self.text);
                text.push(b'\'');
                ByteString::from(text)
            }
        }
    }
}

impl Default for Literal {
    /// `Literal()`: an INVALID literal (never produced by the parser).
    fn default() -> Self {
        Self {
            kind: LiteralKind::Invalid,
            text: ByteString::new(),
        }
    }
}

fn hex_digit(c: u8) -> u8 {
    match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        b'A'..=b'F' => c - b'A' + 10,
        _ => 0,
    }
}

/// `Literal::Verify`: the text conforms to the kind (deserialized literals never render
/// arbitrary SQL text).
pub fn verify_literal(kind: LiteralKind, text: &[u8]) -> roastedduck_serde::Result<()> {
    let all_of = |allowed: &[u8]| text.iter().all(|c| allowed.contains(c));
    let has_digit = || text.iter().any(u8::is_ascii_digit);
    let shown = || String::from_utf8_lossy(text).into_owned();
    let error = |message: String| Err(roastedduck_serde::Error::serialization(message));
    match kind {
        LiteralKind::NullLiteral if !text.is_empty() => {
            error("Invalid NULL literal: text must be empty".to_owned())
        }
        LiteralKind::Boolean if text != b"true" && text != b"false" => {
            error(format!("Invalid BOOLEAN literal text '{}'", shown()))
        }
        LiteralKind::Integer if !has_digit() || !all_of(b"0123456789_-") => {
            error(format!("Invalid INTEGER literal text '{}'", shown()))
        }
        LiteralKind::Numeric if !has_digit() || !all_of(b"0123456789_.eE+-") => {
            error(format!("Invalid NUMERIC literal text '{}'", shown()))
        }
        LiteralKind::Hex if !text.len().is_multiple_of(2) || !text.iter().all(u8::is_ascii_hexdigit) => {
            error(format!("Invalid HEX literal text '{}'", shown()))
        }
        LiteralKind::Bit if !all_of(b"01") => error(format!("Invalid BIT literal text '{}'", shown())),
        LiteralKind::Pointer if text.is_empty() || !all_of(b"0123456789abcdefABCDEFxX") => {
            error(format!("Invalid POINTER literal text '{}'", shown()))
        }
        LiteralKind::Invalid => error("Invalid literal kind".to_owned()),
        _ => Ok(()),
    }
}

/// The digits of an integer literal with single underscores between digits, as the
/// VARCHAR → integer casts accept them; `None` if malformed or beyond i128/u128.
fn parse_integer(text: &[u8]) -> Option<i128> {
    let (negative, digits) = match text.split_first() {
        Some((b'-', rest)) => (true, rest),
        Some((b'+', rest)) => (false, rest),
        _ => (false, text),
    };
    let magnitude = parse_digits(digits)?;
    if negative {
        if magnitude == i128::MAX as u128 + 1 {
            return Some(i128::MIN);
        }
        i128::try_from(magnitude).ok().map(|v| -v)
    } else {
        i128::try_from(magnitude).ok()
    }
}

/// Unsigned digits with single underscores between digits.
fn parse_digits(digits: &[u8]) -> Option<u128> {
    if digits.is_empty() {
        return None;
    }
    let mut value: u128 = 0;
    let mut previous_digit = false;
    for (i, &c) in digits.iter().enumerate() {
        if c == b'_' {
            if !previous_digit || !digits.get(i + 1).is_some_and(u8::is_ascii_digit) {
                return None;
            }
            previous_digit = false;
            continue;
        }
        if !c.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(u128::from(c - b'0'))?;
        previous_digit = true;
    }
    Some(value)
}

/// `NumberToValue`: the smallest integer type that holds the number (`-2147483648` is a
/// BIGINT), a BIGNUM beyond UHUGEINT, a DECIMAL if it has a decimal point and at most 38
/// digits, else a DOUBLE.
pub fn number_to_value(text: &[u8]) -> Result<Value> {
    let mut try_cast_as_integer = true;
    let mut try_cast_as_decimal = true;
    let mut decimal_position = None;
    let mut num_underscores = 0;
    let mut num_integer_underscores = 0;
    for (i, &c) in text.iter().enumerate() {
        match c {
            b'.' => {
                try_cast_as_integer = false;
                decimal_position = Some(i);
            }
            b'e' | b'E' => {
                try_cast_as_integer = false;
                try_cast_as_decimal = false;
            }
            b'_' => {
                num_underscores += 1;
                if decimal_position.is_none() {
                    num_integer_underscores += 1;
                }
            }
            _ => {}
        }
    }
    if try_cast_as_integer {
        if let Some(value) = parse_integer(text) {
            if let Ok(v) = i32::try_from(value)
                && v != i32::MIN
            {
                return Ok(Value::integer(v));
            }
            if let Ok(v) = i64::try_from(value) {
                return Ok(Value::bigint(v));
            }
            return Ok(Value::hugeint(value));
        }
        if !text.starts_with(b"-")
            && let Some(magnitude) = parse_digits(text.strip_prefix(b"+").unwrap_or(text))
        {
            return Ok(Value::uhugeint(magnitude));
        }
        // integers beyond uhugeint keep their precision as a bignum
        if let Some(bignum) = roastedduck_types::bignum::from_text(text) {
            return Ok(Value::bytes(LogicalType::BIGNUM, &bignum));
        }
    }
    let negative = text.first() == Some(&b'-');
    let decimal_offset = if negative { 3 } else { 2 };
    if try_cast_as_decimal
        && let Some(position) = decimal_position
        && text.len() - num_underscores < MAX_WIDTH_DECIMAL + decimal_offset
    {
        let mut width = text.len() - 1 - num_underscores;
        if position > width + num_integer_underscores {
            return Err(Error::parser(format!(
                "Could not convert string \"{}\" to a decimal value",
                String::from_utf8_lossy(text)
            )));
        }
        let scale = width + num_integer_underscores - position;
        if negative {
            width -= 1;
        }
        if width <= MAX_WIDTH_DECIMAL {
            let unscaled = decimal_unscaled(text).ok_or_else(|| {
                Error::conversion(format!(
                    "Could not convert string \"{}\" to DECIMAL({width},{scale})",
                    String::from_utf8_lossy(text)
                ))
            })?;
            return Ok(Value::decimal(unscaled, width as u8, scale as u8));
        }
    }
    // an exponent, or too wide for a decimal
    let cleaned: String = text.iter().filter(|&&c| c != b'_').map(|&c| c as char).collect();
    let value: f64 = cleaned.parse().map_err(|_| {
        Error::conversion(format!(
            "Could not convert string \"{}\" to DOUBLE",
            String::from_utf8_lossy(text)
        ))
    })?;
    Ok(Value::double(value))
}

/// The unscaled value of a decimal number text (its digits without the point).
fn decimal_unscaled(text: &[u8]) -> Option<i128> {
    let (negative, body) = match text.split_first() {
        Some((b'-', rest)) => (true, rest),
        Some((b'+', rest)) => (false, rest),
        _ => (false, text),
    };
    let mut value: i128 = 0;
    let mut any = false;
    for &c in body {
        match c {
            b'0'..=b'9' => {
                value = value.checked_mul(10)?.checked_add(i128::from(c - b'0'))?;
                any = true;
            }
            b'_' | b'.' => {}
            _ => return None,
        }
    }
    any.then_some(if negative { -value } else { value })
}

/// DuckDB's `ConstantExpression`: a literal atom of the query text.
#[derive(Clone, Debug, PartialEq)]
pub struct ConstantExpression {
    /// The literal as written.
    pub literal: Literal,
}

impl ConstantExpression {
    /// The value the literal binds to (`Literal::ToValue`).
    pub fn value(&self) -> Result<Value> {
        self.literal.to_value()
    }

    /// The members written after those of `ParsedExpression`: the `value` before v2.0.0
    /// (`GetValueForSerialization`), the `literal` from it.
    pub(crate) fn serialize_fields(&self, serializer: &mut dyn Serializer) -> roastedduck_serde::Result<()> {
        if serializer.should_serialize(StorageVersion::V2_0_0) {
            serializer.write_property(201, "literal", &self.literal)?;
        } else {
            let value = self
                .literal
                .to_value()
                .map_err(|e| roastedduck_serde::Error::serialization(e.to_string()))?;
            serializer.write_property(200, "value", &value)?;
        }
        Ok(())
    }
}

/// The `CONSTANT` arm of `ParsedExpression::Deserialize`: `DeserializeConstant`, which
/// rebuilds a value written before v2.0.0 as the expression `FromValue` spells it.
pub(crate) fn deserialize_constant(
    deserializer: &mut dyn Deserializer,
    expression_type: &mut ExpressionType,
) -> roastedduck_serde::Result<ParsedExpressionKind> {
    let value: Value = deserializer.read_property_with_explicit_default(200, "value", Value::default())?;
    let literal: Literal =
        deserializer.read_property_with_explicit_default(201, "literal", Literal::default())?;
    if literal.kind != LiteralKind::Invalid {
        return Ok(ParsedExpressionKind::Constant(ConstantExpression { literal }));
    }
    let expression = ParsedExpression::from_value(&value)
        .map_err(|e| roastedduck_serde::Error::serialization(e.to_string()))?;
    *expression_type = expression.expression_type;
    Ok(expression.kind)
}

impl ParsedExpression {
    /// `ConstantExpression::FromLiteral`.
    pub fn literal(literal: Literal) -> Self {
        Self::new(
            ExpressionType::ValueConstant,
            ParsedExpressionKind::Constant(ConstantExpression { literal }),
        )
    }

    /// `ConstantExpression::Null`.
    pub fn null_constant() -> Self {
        Self::literal(Literal::null())
    }

    /// `ConstantExpression::Boolean`.
    pub fn boolean_constant(value: bool) -> Self {
        Self::literal(Literal::boolean(value))
    }

    /// `ConstantExpression::Integer`.
    pub fn integer_constant(value: i64) -> Self {
        Self::literal(Literal::integer(value))
    }

    /// `ConstantExpression::String`.
    pub fn string_constant(text: impl Into<ByteString>) -> Self {
        Self::literal(Literal::string(text))
    }

    /// The expression the parser produces for `value` (`ConstantExpression::FromValue`);
    /// a value without a SQL spelling becomes a cast of its text.
    #[allow(
        clippy::needless_pass_by_value,
        reason = "callers build the value in place, as for the C++ ConstantExpression(Value)"
    )]
    pub fn constant(value: Value) -> Self {
        Self::from_value(&value).unwrap_or_else(|_| {
            let text = value.to_varchar_bytes().unwrap_or_default();
            Self::cast(Self::string_constant(text), value.logical_type())
        })
    }

    /// The literal of a constant expression.
    pub fn as_literal(&self) -> Option<&Literal> {
        match &self.kind {
            ParsedExpressionKind::Constant(constant) => Some(&constant.literal),
            _ => None,
        }
    }

    /// `ExportAggregateFunction::StateToSQL`. The storage value alone does
    /// not identify its aggregate, signature, constant parameters or sort order.
    pub fn aggregate_state_sql(ty: &LogicalType, storage: Self) -> Result<Self> {
        let unsupported = || Error::not_implemented("Aggregate state SQL parameters are not representable");
        let info = ty.extension_info().ok_or_else(unsupported)?;
        let name = info
            .properties
            .get("function_name")
            .filter(|value| !value.is_null() && value.logical_type().id() == LogicalTypeId::Varchar)
            .ok_or_else(unsupported)?;
        let parameters = info
            .properties
            .get("parameters")
            .filter(|value| !value.is_null() && value.logical_type().id() == LogicalTypeId::List)
            .ok_or_else(unsupported)?;
        let (types, constants) = parameters.aggregate_state_parameters()?;
        // The canonical ANY marker has no ordinary SQL value type. In
        // every other case TYPE values preserve nested collations.
        let has_any = types.contains(&LogicalType::ANY);
        let mut signature = Vec::with_capacity(types.len());
        let mut args = Vec::with_capacity(types.len());
        for (i, ty) in types.into_iter().enumerate() {
            signature.push(if has_any {
                if (ty != LogicalType::ANY && TypeExpression::from_logical_type(&ty).is_err())
                    || ty.contains_type(|child| matches!(child.info(), Some(TypeInfo::String(info)) if !info.collation.is_empty()))
                {
                    return Err(unsupported());
                }
                Value::try_varchar(ty.to_bytes().as_bytes())?
            } else {
                Value::type_value(ty)
            });
            let constant = match constants.get(&i) {
                Some(value) => Self::from_value(value)?,
                None => Self::null_constant(),
            };
            args.push(cast_to(&LogicalType::variant(), constant)?);
        }
        let member = if has_any {
            LogicalType::VARCHAR
        } else {
            LogicalType::simple(LogicalTypeId::Type)
        };
        let mut arguments = vec![
            storage,
            Self::from_value(name)?,
            Self::from_value(&Value::list(member, signature))?,
            value_function("list_value", args),
        ];
        if let Some(orders) = info.properties.get("order_bys") {
            arguments.push(Self::from_value(orders)?);
        }
        Ok(value_function("to_aggregate_state", arguments))
    }

    /// `ConstantExpression::FromValue`: a literal when it binds to the same value, the
    /// constructor call the parser produces for a nested value, or a cast otherwise.
    pub fn from_value(value: &Value) -> Result<Self> {
        let ty = value.logical_type();
        if ty.is_aggregate_state() {
            let storage = value.clone().reinterpret(ty.without_alias());
            return Self::aggregate_state_sql(ty, Self::from_value(&storage)?);
        }
        if let Some(TypeInfo::String(info)) = ty.info()
            && ty.id() == LogicalTypeId::Varchar
            && !info.collation.is_empty()
        {
            let plain = value.clone().reinterpret(LogicalType::VARCHAR);
            let mut result = Self::from_value(&plain)?;
            if ty.alias().is_some() {
                result = cast_to(ty, result)?;
            }
            return Ok(Self::new(
                ExpressionType::Collate,
                ParsedExpressionKind::Collate(CollateExpression {
                    child: Box::new(result),
                    collation: info.collation.clone(),
                }),
            ));
        }
        if ty.id() == LogicalTypeId::Type {
            if value.is_null() {
                return cast_to(ty, Self::null_constant());
            }
            let inner = value
                .as_type()
                .ok_or_else(|| Error::internal("TYPE value without a type"))?;
            // Value(LogicalType) in DuckDB is a typed NULL. Wrapping the type in a
            // TYPE value again would recurse without ever reaching the represented type.
            let argument = Self::from_value(&Value::null(inner.clone()))?;
            return Ok(value_function("get_type", vec![argument]));
        }
        if ty.contains_type(|child| {
            child.id() == LogicalTypeId::Enum && child.enum_values().is_none_or(<[ByteString]>::is_empty)
        }) {
            return Err(Error::not_implemented(
                "The nested value type has no SQL constructor",
            ));
        }
        if ty.id() == LogicalTypeId::Geometry {
            let geometry = geometry_expression(value)?;
            return if ty.alias().is_some() {
                cast_to(ty, geometry)
            } else {
                Ok(geometry)
            };
        }
        if ty.id() == LogicalTypeId::LegacyAggregateState {
            return Err(Error::not_implemented(format!(
                "The value type {ty} has no SQL constructor yet"
            )));
        }
        if requires_nested_constructor(ty) {
            return nested_value_expression(ty, Some(value));
        }
        if !value.is_null() && ty.id() == LogicalTypeId::Interval {
            let interval = value
                .as_interval()
                .ok_or_else(|| Error::internal("INTERVAL value without payload"))?;
            let part = |name: &str, v: Value| -> Result<Self> {
                Ok(value_function(name, vec![Self::from_value(&v)?]))
            };
            let months_and_days = value_function(
                "add",
                vec![
                    part("to_months", Value::integer(interval.months))?,
                    part("to_days", Value::integer(interval.days))?,
                ],
            );
            let result = value_function(
                "add",
                vec![
                    months_and_days,
                    part("to_microseconds", Value::bigint(interval.micros))?,
                ],
            );
            return if ty.alias().is_some() {
                cast_to(ty, result)
            } else {
                Ok(result)
            };
        }
        if value.is_null() {
            if ty.id() == LogicalTypeId::SqlNull {
                return Ok(Self::null_constant());
            }
            return cast_to(ty, Self::null_constant());
        }
        match ty.id() {
            LogicalTypeId::Boolean => {
                literal_or_cast(Literal::boolean(value.as_bool().unwrap_or(false)), value)
            }
            LogicalTypeId::Varchar => {
                let text = value.as_bytes().unwrap_or_default();
                literal_or_cast(Literal::string(text), value)
            }
            LogicalTypeId::Float | LogicalTypeId::Double => {
                let double = value.as_f64().unwrap_or_default();
                if (double == 0.0 && double.is_sign_negative()) || double.is_nan() {
                    return string_cast(value);
                }
                if double.is_infinite() {
                    // an out-of-range number literal is the SQL spelling of infinity
                    let text = if double < 0.0 { "-1e1000" } else { "1e1000" };
                    return literal_or_cast(Literal::number(text), value);
                }
                literal_or_cast(Literal::number(value.to_varchar()?), value)
            }
            LogicalTypeId::TinyInt
            | LogicalTypeId::SmallInt
            | LogicalTypeId::Integer
            | LogicalTypeId::BigInt
            | LogicalTypeId::HugeInt
            | LogicalTypeId::UTinyInt
            | LogicalTypeId::USmallInt
            | LogicalTypeId::UInteger
            | LogicalTypeId::UBigInt
            | LogicalTypeId::UHugeInt
            | LogicalTypeId::Bignum
            | LogicalTypeId::Decimal => literal_or_cast(Literal::number(value.to_varchar()?), value),
            LogicalTypeId::Blob => {
                let bytes = value.as_bytes().unwrap_or_default();
                let hex = bytes.iter().fold(String::new(), |mut hex, b| {
                    let _ = write!(hex, "{b:02X}");
                    hex
                });
                literal_or_cast(Literal::hex(hex)?, value)
            }
            LogicalTypeId::Bit => literal_or_cast(Literal::bit(value.to_varchar()?)?, value),
            LogicalTypeId::Variant => variant_expression(value),
            LogicalTypeId::Struct | LogicalTypeId::Tuple => struct_expression(value),
            LogicalTypeId::Pointer => Ok(Self::literal(Literal::pointer(
                value.as_u64().unwrap_or_default(),
            ))),
            LogicalTypeId::List => {
                let children = value.children().unwrap_or_default();
                if children.is_empty() {
                    return cast_to(ty, list_value_expression(Vec::new()));
                }
                Ok(list_value_expression(child_expressions(children)?))
            }
            LogicalTypeId::Array => {
                let children = value.children().unwrap_or_default();
                if children.is_empty() {
                    return cast_to(ty, list_value_expression(Vec::new()));
                }
                cast_to(ty, value_function("array_value", child_expressions(children)?))
            }
            LogicalTypeId::Map => map_expression(value),
            LogicalTypeId::Union => {
                let (tag, member) = value
                    .union_tag_and_value()
                    .ok_or_else(|| Error::internal("UNION value without a tag"))?;
                let members = ty.union_members().unwrap_or_default();
                let name = members
                    .get(usize::from(tag))
                    .map(|(name, _)| name.clone())
                    .unwrap_or_default();
                let child = Self::from_value(member)?.with_alias(name.clone());
                let function = Self::function_with_arguments(
                    QualifiedName::from_parts("system", &crate::SchemaKey::new("main"), "union_value"),
                    vec![FunctionArgument::named(name, child)],
                );
                cast_to(ty, function)
            }
            _ => string_cast(value),
        }
    }
}

/// Rebuild from the WKB payload so coordinates keep all their bits. A
/// typed NULL with a CRS needs a non-null type witness in the unused arm.
fn geometry_expression(value: &Value) -> Result<ParsedExpression> {
    let crs = match value.logical_type().info() {
        Some(TypeInfo::Geo(info)) if !info.crs.definition.is_empty() => Some(&info.crs.definition),
        _ => None,
    };
    let geometry = if value.is_null() {
        let input = if crs.is_some() {
            ParsedExpression::string_constant("GEOMETRYCOLLECTION EMPTY")
        } else {
            ParsedExpression::null_constant()
        };
        cast_to(&LogicalType::GEOMETRY, input)?
    } else {
        let bytes = value
            .as_bytes()
            .ok_or_else(|| Error::internal("Missing geometry bytes"))?;
        value_function(
            "st_geomfromwkb",
            vec![ParsedExpression::from_value(&Value::blob(bytes))?],
        )
    };
    let Some(crs) = crs else { return Ok(geometry) };
    let result = value_function(
        "st_setcrs",
        vec![geometry, ParsedExpression::string_constant(crs.as_bytes())],
    );
    if !value.is_null() {
        return Ok(result);
    }
    let check = CaseCheck {
        when_expr: Box::new(ParsedExpression::boolean_constant(false)),
        then_expr: Box::new(result),
    };
    Ok(ParsedExpression::new(
        ExpressionType::CaseExpr,
        ParsedExpressionKind::Case(CaseExpression::new(
            vec![check],
            ParsedExpression::null_constant(),
        )),
    ))
}

fn requires_nested_constructor(ty: &LogicalType) -> bool {
    ty.id() == LogicalTypeId::Tuple
        || (ty.is_nested()
            && ty.contains_type(|child| {
                child.is_aggregate_state()
                    || child.id() == LogicalTypeId::Type
                    || matches!(child.info(), Some(TypeInfo::Geo(info)) if !info.crs.definition.is_empty())
                    || matches!(child.info(), Some(TypeInfo::String(info)) if !info.collation.is_empty())
            }))
}

/// Type syntax cannot express a collation inside a composite type.
/// Construct the leaves with their own types. A typed NULL or empty
/// list obtains its type from an unreachable branch of CASE.
fn nested_value_expression(ty: &LogicalType, value: Option<&Value>) -> Result<ParsedExpression> {
    use LogicalTypeId as L;
    if !requires_nested_constructor(ty) {
        let typed = value.map_or_else(|| Value::null(ty.clone()), |v| v.clone().reinterpret(ty.clone()));
        return ParsedExpression::from_value(&typed);
    }
    let children = value.and_then(Value::children);
    let empty = ty.id() == L::List && children.is_some_and(<[Value]>::is_empty);
    if empty || value.is_some_and(Value::is_null) {
        let check = CaseCheck {
            when_expr: Box::new(ParsedExpression::boolean_constant(false)),
            then_expr: Box::new(nested_value_expression(ty, None)?),
        };
        let fallback = if empty {
            list_value_expression(Vec::new())
        } else {
            ParsedExpression::null_constant()
        };
        return Ok(ParsedExpression::new(
            ExpressionType::CaseExpr,
            ParsedExpressionKind::Case(CaseExpression::new(vec![check], fallback)),
        ));
    }
    let mut arguments = Vec::new();
    let constructor = match ty.id() {
        L::List | L::Array => {
            let child = ty
                .child_type()
                .ok_or_else(|| Error::internal("missing nested child type"))?;
            let size = ty
                .array_child()
                .map_or_else(|| children.map_or(1, <[Value]>::len), |(_, len)| len as usize);
            for i in 0..size {
                arguments.push(FunctionArgument::new(nested_value_expression(
                    child,
                    children.and_then(|v| v.get(i)),
                )?));
            }
            if ty.id() == L::List {
                "list_value"
            } else {
                "array_value"
            }
        }
        L::Struct | L::Tuple => {
            for (i, (name, child)) in ty.struct_children().unwrap_or_default().iter().enumerate() {
                let expr = nested_value_expression(child, children.and_then(|v| v.get(i)))?;
                arguments.push(FunctionArgument::named(
                    name.clone(),
                    expr.with_alias(name.clone()),
                ));
            }
            if ty.id() == L::Tuple { "row" } else { "struct_pack" }
        }
        L::Union if ty.union_members().is_some_and(|members| members.len() == 1) => {
            let (name, child) = &ty.union_members().unwrap_or_default()[0];
            let member = value.and_then(Value::union_tag_and_value).map(|(_, v)| v);
            arguments.push(FunctionArgument::named(
                name.clone(),
                nested_value_expression(child, member)?,
            ));
            "union_value"
        }
        L::Map => {
            let (key, val) = ty
                .map_key_value()
                .ok_or_else(|| Error::internal("missing map types"))?;
            for (idx, field) in [key, val].into_iter().enumerate() {
                let entries = children
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|pair| pair.children()?.get(idx).cloned())
                    .collect();
                let list = Value::list(field.clone(), entries);
                arguments.push(FunctionArgument::new(ParsedExpression::from_value(&list)?));
            }
            "map"
        }
        _ => return Err(Error::not_implemented("The nested value type has no SQL constructor")),
    };
    let result = ParsedExpression::function_with_arguments(
        QualifiedName::from_parts("system", &crate::SchemaKey::new("main"), constructor),
        arguments,
    );
    if ty.alias().is_some() {
        cast_to(ty, result)
    } else {
        Ok(result)
    }
}

/// `RoundTrips`: binding the literal yields exactly this value (type and contents).
fn literal_or_cast(literal: Literal, value: &Value) -> Result<ParsedExpression> {
    let round_trips = literal
        .to_value()
        .is_ok_and(|bound| bound.logical_type() == value.logical_type() && bound == *value);
    let expression = ParsedExpression::literal(literal);
    if round_trips {
        Ok(expression)
    } else {
        cast_to(value.logical_type(), expression)
    }
}

fn string_cast(value: &Value) -> Result<ParsedExpression> {
    cast_to(
        value.logical_type(),
        ParsedExpression::string_constant(value.to_varchar_bytes()?),
    )
}

fn cast_to(ty: &LogicalType, child: ParsedExpression) -> Result<ParsedExpression> {
    Ok(ParsedExpression::new(
        ExpressionType::OperatorCast,
        ParsedExpressionKind::Cast(CastExpression {
            child: Box::new(child),
            cast_type: Box::new(ParsedExpression::type_expression(
                TypeExpression::from_logical_type(ty)?,
            )),
            try_cast: false,
        }),
    ))
}

/// A call of the system function `name`.
fn value_function(name: &str, arguments: Vec<ParsedExpression>) -> ParsedExpression {
    ParsedExpression::function_with_arguments(
        QualifiedName::from_parts("system", &crate::SchemaKey::new("main"), name),
        arguments.into_iter().map(FunctionArgument::new).collect(),
    )
}

fn list_value_expression(children: Vec<ParsedExpression>) -> ParsedExpression {
    value_function("list_value", children)
}

fn child_expressions(values: &[Value]) -> Result<Vec<ParsedExpression>> {
    values.iter().map(ParsedExpression::from_value).collect()
}

/// Inspect the original VARIANT tree before converting any objects to
/// STRUCTs, whose identifiers are case insensitive and cannot be empty.
fn variant_expression(value: &Value) -> Result<ParsedExpression> {
    use roastedduck_types::variant::{VariantAccess, VariantData, VariantLogicalType as V};
    let data = VariantData::from_value(value)?.ok_or_else(|| Error::internal("missing VARIANT payload"))?;
    let mut pending = vec![0];
    while let Some(index) = pending.pop() {
        let kind = data.type_id(index)?;
        if !matches!(kind, V::Object | V::Array) {
            continue;
        }
        let nested = data.nested(index)?;
        let mut names = std::collections::HashSet::new();
        for i in 0..nested.child_count {
            let child = data.child(nested, i)?;
            if kind == V::Object {
                let key = data.child_key(child)?;
                if key.is_empty() || !names.insert(key.to_ascii_lowercase()) {
                    return Err(Error::not_implemented(
                        "VARIANT object keys cannot be represented by a struct literal",
                    ));
                }
            }
            pending.push(child.values_index);
        }
    }
    let payload = data.to_sql_value(0)?;
    let typed = cast_to(payload.logical_type(), ParsedExpression::from_value(&payload)?)?;
    cast_to(value.logical_type(), typed)
}

fn struct_expression(value: &Value) -> Result<ParsedExpression> {
    let ty = value.logical_type();
    let children = value.children().unwrap_or_default();
    if ty.is_unnamed_struct() {
        return Ok(value_function("row", child_expressions(children)?));
    }
    let names = ty.struct_children().unwrap_or_default();
    let mut arguments = Vec::with_capacity(children.len());
    for (child, (name, _)) in children.iter().zip(names) {
        let expression = ParsedExpression::from_value(child)?.with_alias(name.clone());
        arguments.push(FunctionArgument::named(name.clone(), expression));
    }
    Ok(ParsedExpression::function_with_arguments(
        QualifiedName::from_parts("system", &crate::SchemaKey::new("main"), "struct_pack"),
        arguments,
    ))
}

fn map_expression(value: &Value) -> Result<ParsedExpression> {
    let mut keys = Vec::new();
    let mut values = Vec::new();
    for entry in value.children().unwrap_or_default() {
        let pair = entry.children().unwrap_or_default();
        if let [key, value] = pair {
            keys.push(ParsedExpression::from_value(key)?);
            values.push(ParsedExpression::from_value(value)?);
        }
    }
    let map = value_function(
        "map",
        vec![list_value_expression(keys), list_value_expression(values)],
    );
    // the map constructor cannot reproduce empty or NULL-only key/value types
    cast_to(value.logical_type(), map)
}

impl TypeExpression {
    /// `TypeExpression(name, children)`.
    pub fn new(name: impl Into<ByteString>, children: Vec<ParsedExpression>) -> Self {
        Self {
            children,
            qualified_name: QualifiedName::new(name),
        }
    }

    /// The type's name (`GetTypeName`).
    pub fn type_name(&self) -> &ByteString {
        self.qualified_name.name()
    }

    /// The type's schema qualification as a schema key, or empty.
    pub fn schema(&self) -> crate::SchemaKey {
        self.qualified_name.schema_key()
    }

    /// The type's catalog qualification, or empty.
    pub fn catalog(&self) -> &ByteString {
        self.qualified_name.catalog()
    }

    /// `TypeExpression::FromLogicalType`: the unbound type expression a resolved type is
    /// written as (a user type by its alias, a built-in type by its name and parameters).
    pub fn from_logical_type(ty: &LogicalType) -> Result<Self> {
        if let Some(TypeInfo::Unbound(info)) = ty.info()
            && ty.id() == LogicalTypeId::Unbound
        {
            return type_expression_from_unbound(info);
        }
        if let Some(alias) = ty.alias()
            && !alias.is_empty()
        {
            let mut children = Vec::new();
            if let Some(extension) = ty.extra_info().and_then(|info| info.extension_info.as_ref()) {
                for modifier in &extension.modifiers {
                    children.push(ParsedExpression::from_value(&modifier.value)?);
                }
            }
            return Ok(Self::new(alias.clone(), children));
        }
        let name = builtin_type_name(ty.id()).ok_or_else(|| {
            Error::internal(format!("Type '{ty}' cannot be expressed as a type expression"))
        })?;
        let type_child = |ty: &LogicalType, name: &ByteString| -> Result<ParsedExpression> {
            let expression = Self::from_logical_type(ty)?;
            Ok(ParsedExpression::new(
                ExpressionType::Type,
                ParsedExpressionKind::Type(Box::new(expression)),
            )
            .with_alias(name.clone()))
        };
        let mut children = Vec::new();
        match ty.id() {
            LogicalTypeId::Decimal => {
                let (width, scale) = ty.decimal_properties().unwrap_or((18, 3));
                children.push(ParsedExpression::integer_constant(i64::from(width)));
                children.push(ParsedExpression::integer_constant(i64::from(scale)));
            }
            LogicalTypeId::Varchar => {
                if let Some(TypeInfo::String(info)) = ty.info()
                    && !info.collation.is_empty()
                {
                    children.push(
                        ParsedExpression::string_constant(info.collation.clone()).with_alias("collation"),
                    );
                }
            }
            LogicalTypeId::Enum => {
                for value in ty.enum_values().unwrap_or_default() {
                    children.push(ParsedExpression::string_constant(value.clone()));
                }
            }
            LogicalTypeId::List => {
                if let Some(child) = ty.child_type() {
                    children.push(type_child(child, &ByteString::new())?);
                }
            }
            LogicalTypeId::Array => {
                if let Some((child, size)) = ty.array_child() {
                    children.push(type_child(child, &ByteString::new())?);
                    if size != 0 {
                        children.push(ParsedExpression::integer_constant(i64::from(size)));
                    }
                }
            }
            LogicalTypeId::Struct => {
                for (name, child) in ty.struct_children().unwrap_or_default() {
                    children.push(type_child(child, name)?);
                }
            }
            LogicalTypeId::Tuple => {
                for (_, child) in ty.struct_children().unwrap_or_default() {
                    children.push(type_child(child, &ByteString::new())?);
                }
            }
            LogicalTypeId::Map => {
                if let Some((key, value)) = ty.map_key_value() {
                    children.push(type_child(key, &ByteString::new())?);
                    children.push(type_child(value, &ByteString::new())?);
                }
            }
            LogicalTypeId::Union => {
                for (name, member) in ty.union_members().unwrap_or_default() {
                    children.push(type_child(member, name)?);
                }
            }
            _ => {}
        }
        Ok(Self::new(name, children))
    }

    /// The type expression as roastedDuck's UNBOUND type, which the binder resolves.
    pub fn to_unbound_type(&self) -> Result<LogicalType> {
        self.to_unbound_type_at(None, 0)
    }

    /// The UNBOUND type of a type expression written at `query_location`.
    pub fn to_unbound_type_at(
        &self,
        query_location: Option<u64>,
        query_location_length: u32,
    ) -> Result<LogicalType> {
        Ok(LogicalType::with_info(
            LogicalTypeId::Unbound,
            TypeInfo::Unbound(self.to_unbound_info(query_location, query_location_length)?),
        ))
    }

    fn to_unbound_info(
        &self,
        query_location: Option<u64>,
        query_location_length: u32,
    ) -> Result<UnboundTypeInfo> {
        let parameters = self
            .children
            .iter()
            .map(|child| {
                let value = match &child.kind {
                    ParsedExpressionKind::Constant(constant) => {
                        TypeParameterValue::Constant(constant.literal.to_value()?)
                    }
                    ParsedExpressionKind::Type(ty) => TypeParameterValue::Type(
                        ty.to_unbound_info(child.query_location, child.query_location_length)?,
                    ),
                    // `UnwrapIntegerParameterCasts`: an integer literal cast to an integral
                    // type, as a 1.x type parameter value reads back (`CAST(3 AS BIGINT)`)
                    ParsedExpressionKind::Cast(cast) if integral_parameter(cast).is_some() => {
                        let (target, value) = integral_parameter(cast).unwrap_or_default();
                        TypeParameterValue::Constant(Value::from_i64_as(&target, value))
                    }
                    _ => {
                        return Err(Error::parser("Expected a constant or a type as type parameter"));
                    }
                };
                Ok(TypeParameter {
                    name: child.alias.clone(),
                    value,
                    query_location: child.query_location,
                    query_location_length: child.query_location_length,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(UnboundTypeInfo {
            catalog: self.qualified_name.catalog().clone(),
            schema: self.qualified_name.schema_key(),
            name: self.qualified_name.name().clone(),
            parameters,
            query_location,
            query_location_length,
        })
    }

    /// `UnboundType::TryDefaultBind`: a built-in type, or the UNBOUND type of this
    /// expression.
    pub fn try_default_bind(&self) -> Result<LogicalType> {
        self.try_default_bind_at(None, 0)
    }

    /// [`Self::try_default_bind`] of the type expression written at `query_location`, which
    /// an UNBOUND result keeps (`LogicalType::UNBOUND(type_expr.Copy())`).
    pub fn try_default_bind_at(
        &self,
        query_location: Option<u64>,
        query_location_length: u32,
    ) -> Result<LogicalType> {
        self.to_unbound_info(query_location, query_location_length)
            .map_err(|_| {
                Error::invalid_input(
                    "Cannot default bind unbound type with non-type, non-expression parameter",
                )
            })?
            .default_bind()
    }
}

/// The type expression an [`UnboundTypeInfo`] stands for.
pub fn type_expression_from_unbound(info: &UnboundTypeInfo) -> Result<TypeExpression> {
    let children = info
        .parameters
        .iter()
        .map(|parameter| {
            let mut child = match &parameter.value {
                // `UnwrapIntegerParameterCasts`: the width of an integer parameter does not
                // matter, so a 1.x typed value (the size of `FLOAT[3]` is a BIGINT) becomes
                // the literal the parser produces
                TypeParameterValue::Constant(value)
                    if value.logical_type().is_integral()
                        && !value.is_null()
                        && value.to_varchar_bytes().is_ok() =>
                {
                    ParsedExpression::literal(Literal {
                        kind: LiteralKind::Integer,
                        text: value.to_varchar_bytes()?,
                    })
                }
                TypeParameterValue::Constant(value) => ParsedExpression::from_value(value)?,
                // nested types (`INT[][]...`) recurse once per level, on a grown stack
                TypeParameterValue::Type(inner) => ParsedExpression::new(
                    ExpressionType::Type,
                    ParsedExpressionKind::Type(Box::new(roastedduck_common::stack::grow(|| {
                        type_expression_from_unbound(inner)
                    })?)),
                ),
            };
            child.alias.clone_from(&parameter.name);
            child.query_location = parameter.query_location;
            child.query_location_length = parameter.query_location_length;
            Ok(child)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(TypeExpression {
        children,
        qualified_name: QualifiedName::from_parts(info.catalog.clone(), &info.schema, info.name.clone()),
    })
}

/// `BuiltinTypeName`: the name a built-in type is spelled with.
const fn builtin_type_name(id: LogicalTypeId) -> Option<&'static str> {
    Some(match id {
        LogicalTypeId::Boolean => "BOOLEAN",
        LogicalTypeId::TinyInt => "TINYINT",
        LogicalTypeId::SmallInt => "SMALLINT",
        LogicalTypeId::Integer => "INTEGER",
        LogicalTypeId::BigInt => "BIGINT",
        LogicalTypeId::HugeInt => "HUGEINT",
        LogicalTypeId::UTinyInt => "UTINYINT",
        LogicalTypeId::USmallInt => "USMALLINT",
        LogicalTypeId::UInteger => "UINTEGER",
        LogicalTypeId::UBigInt => "UBIGINT",
        LogicalTypeId::UHugeInt => "UHUGEINT",
        LogicalTypeId::Float => "FLOAT",
        LogicalTypeId::Double => "DOUBLE",
        LogicalTypeId::Bignum => "BIGNUM",
        LogicalTypeId::Date => "DATE",
        LogicalTypeId::Time => "TIME",
        LogicalTypeId::TimeNs => "TIME_NS",
        LogicalTypeId::TimeTz => "TIMETZ",
        LogicalTypeId::Timestamp => "TIMESTAMP_US",
        LogicalTypeId::TimestampSec => "TIMESTAMP_S",
        LogicalTypeId::TimestampMs => "TIMESTAMP_MS",
        LogicalTypeId::TimestampNs => "TIMESTAMP_NS",
        LogicalTypeId::TimestampTz => "TIMESTAMPTZ",
        LogicalTypeId::TimestampTzNs => "TIMESTAMPTZ_NS",
        LogicalTypeId::Interval => "INTERVAL",
        LogicalTypeId::Varchar => "VARCHAR",
        LogicalTypeId::Blob => "BLOB",
        LogicalTypeId::Bit => "BIT",
        LogicalTypeId::Uuid => "UUID",
        LogicalTypeId::SqlNull => "NULL",
        LogicalTypeId::Type => "TYPE",
        LogicalTypeId::Variant => "VARIANT",
        LogicalTypeId::Geometry => "GEOMETRY",
        LogicalTypeId::Decimal => "DECIMAL",
        LogicalTypeId::Enum => "ENUM",
        LogicalTypeId::List => "LIST",
        LogicalTypeId::Array => "ARRAY",
        LogicalTypeId::Struct => "STRUCT",
        LogicalTypeId::Tuple => "TUPLE",
        LogicalTypeId::Map => "MAP",
        LogicalTypeId::Union => "UNION",
        _ => return None,
    })
}

impl FunctionArgument {
    /// An unnamed argument.
    pub fn new(expression: ParsedExpression) -> Self {
        Self {
            name: ByteString::new(),
            expression: Box::new(expression),
        }
    }

    /// An argument from a 1.5-style child: its alias, if any, is its name (the parser
    /// sets both for `name := expression`).
    pub fn from_child(expression: ParsedExpression) -> Self {
        Self {
            name: expression.alias.clone(),
            expression: Box::new(expression),
        }
    }

    /// A named argument (`name := expression`).
    pub fn named(name: impl Into<ByteString>, expression: ParsedExpression) -> Self {
        Self {
            name: name.into(),
            expression: Box::new(expression),
        }
    }

    /// `HasName`.
    pub fn has_name(&self) -> bool {
        !self.name.is_empty()
    }
}

impl CaseExpression {
    /// `CASE WHEN check THEN value ... ELSE else_expr END`.
    pub fn new(case_checks: Vec<CaseCheck>, else_expr: ParsedExpression) -> Self {
        Self {
            case_checks,
            else_expr: Box::new(else_expr),
        }
    }
}

impl FunctionExpression {
    /// A call with `arguments`, its name lowercased (the C++ constructors).
    pub fn new(mut name: QualifiedName, arguments: Vec<FunctionArgument>) -> Self {
        if let Some(last) = name.path.last_mut() {
            *last = last.to_ascii_lowercase();
        }
        Self {
            qualified_name: name,
            arguments,
            filter: None,
            order_bys: crate::OrderModifier { orders: Vec::new() },
            distinct: false,
            is_operator: false,
            export_state: false,
            is_legacy_function_call: false,
        }
    }
}

/// The integral type and value of `CAST(<integer literal> AS <integral type>)`.
fn integral_parameter(cast: &CastExpression) -> Option<(LogicalType, i64)> {
    let ParsedExpressionKind::Constant(constant) = &cast.child.kind else {
        return None;
    };
    if constant.literal.kind != LiteralKind::Integer {
        return None;
    }
    let target = cast.target_type().try_default_bind().ok()?;
    if !target.is_integral() {
        return None;
    }
    Some((target, constant.literal.try_get_i64()?))
}
