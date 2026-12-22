//! Constants of a statement that may go to the server: literals, and what the optimizer writes
//! for values that no literal has.
use roastedduck_ast::{
    FunctionArgument, FunctionExpression, ParsedExpression, ParsedExpressionKind, TypeExpression,
};
use roastedduck_common::ByteString;
use roastedduck_function::cast::ValueCast;
use roastedduck_types::{Date, Interval, LogicalType, LogicalTypeId, Value, builtin_type_id};

const MAX_DECIMAL_WIDTH: u8 = 38;

/// The value of a literal, or of a cast of one (`TryGetConstantValue`).
pub(super) fn constant_value(expression: &ParsedExpression) -> Option<Value> {
    match &expression.kind {
        ParsedExpressionKind::Constant(constant) => constant.value().ok(),
        ParsedExpressionKind::Cast(cast) if !cast.try_cast => {
            let ParsedExpressionKind::Constant(constant) = &cast.child.kind else {
                return None;
            };
            let target = builtin_type(cast.target_type())?;
            constant.value().ok()?.try_cast(&target).ok()
        }
        _ => None,
    }
}

pub(super) fn constant_integer(expression: &ParsedExpression) -> Option<i64> {
    let value = constant_value(expression)?;
    if !value.logical_type().is_integral() {
        return None;
    }
    value.as_i128()?.try_into().ok()
}

/// Whether this is a number that means the position of a column in `ORDER BY` and `GROUP BY`.
pub(super) fn is_position(expression: &ParsedExpression) -> bool {
    matches!(expression.kind, ParsedExpressionKind::Constant(_)) && constant_integer(expression).is_some()
}

pub(super) fn is_integer_from(expression: &ParsedExpression, minimum: i64) -> bool {
    constant_integer(expression).is_some_and(|value| value >= minimum)
}

pub(super) fn constant_string(expression: &ParsedExpression) -> Option<String> {
    let value = constant_value(expression)?;
    if value.logical_type().id() != LogicalTypeId::Varchar {
        return None;
    }
    value.as_str().map(str::to_owned)
}

/// The interval of `add(add(to_months(m), to_days(d)), to_microseconds(us))`, as intervals are
/// written in a parse tree.
pub(super) fn interval_literal(expression: &ParsedExpression) -> Option<Interval> {
    let [date, micros] = system_call(expression, b"add")?;
    let [months, days] = system_call(date, b"add")?;
    let part = |expression, name| {
        let [amount] = system_call(expression, name)?;
        constant_integer(amount)
    };
    Some(Interval {
        months: part(months, b"to_months")?.try_into().ok()?,
        days: part(days, b"to_days")?.try_into().ok()?,
        micros: part(micros, b"to_microseconds")?,
    })
}

/// The arguments of a call of `system.main.<name>`.
fn system_call<'a, const N: usize>(
    expression: &'a ParsedExpression,
    name: &[u8],
) -> Option<[&'a ParsedExpression; N]> {
    let ParsedExpressionKind::Function(function) = &expression.kind else {
        return None;
    };
    let FunctionExpression {
        qualified_name,
        arguments,
        filter: None,
        distinct: false,
        ..
    } = &**function
    else {
        return None;
    };
    let path = qualified_name.path.iter().map(ByteString::as_bytes);
    if !path.eq([b"system".as_slice(), b"main", name]) || arguments.iter().any(FunctionArgument::has_name) {
        return None;
    }
    let arguments: Vec<_> = function.children().collect();
    arguments.try_into().ok()
}

/// The type that a name means here, if it is built in and has no parts of its own
/// (`ResolveType`): the server may have another type of that name.
pub(super) fn builtin_type(ty: &TypeExpression) -> Option<LogicalType> {
    if ty.qualified_name.path.len() > 1 {
        return None;
    }
    let id = builtin_type_id(ty.type_name())?;
    match id {
        LogicalTypeId::Decimal => {
            let mut modifiers = ty.children.iter().map(constant_integer);
            let (width, scale) = match ty.children.len() {
                0 => (18, 3),
                1 => (modifiers.next()??, 0),
                2 => (modifiers.next()??, modifiers.next()??),
                _ => return None,
            };
            let width = u8::try_from(width).ok()?;
            let scale = u8::try_from(scale).ok()?;
            ((1..=MAX_DECIMAL_WIDTH).contains(&width) && scale <= width)
                .then(|| LogicalType::decimal(width, scale))
        }
        // A length is no limit in DuckDB.
        LogicalTypeId::Varchar => ty
            .children
            .iter()
            .all(is_position)
            .then_some(LogicalType::VARCHAR),
        LogicalTypeId::Enum => None,
        _ => {
            let ty_without_modifiers = LogicalType::simple(id);
            (ty.children.is_empty() && !ty_without_modifiers.is_nested()).then_some(ty_without_modifiers)
        }
    }
}

/// Whether a value can be written as a constant of the server.
pub(super) fn supports_value(value: &Value) -> bool {
    use LogicalTypeId as L;
    if value.is_null() {
        return true;
    }
    match value.logical_type().id() {
        L::Boolean
        | L::TinyInt
        | L::SmallInt
        | L::Integer
        | L::BigInt
        | L::HugeInt
        | L::UTinyInt
        | L::USmallInt
        | L::UInteger
        | L::UBigInt
        | L::UHugeInt
        | L::Float
        | L::Double
        | L::Decimal
        | L::Time
        | L::Interval
        | L::Uuid
        | L::Blob => true,
        // The server's text has no NUL.
        L::Varchar => value.as_str().is_some_and(|text| !text.contains('\0')),
        L::Date => value.as_date().is_some_and(supports_date),
        L::Timestamp | L::TimestampTz => value
            .as_timestamp()
            .is_some_and(|timestamp| !timestamp.is_finite() || supports_date(timestamp.to_date())),
        _ => false,
    }
}

/// Other years are written in another way: before Christ with `BC`.
fn supports_date(date: Date) -> bool {
    !date.is_finite() || (1..=9999).contains(&date.year())
}

/// Whether the server has a type that casts to `ty` give the same values for; that depends on
/// the type which is cast, too.
pub(super) fn supports_cast_to(ty: &LogicalType) -> bool {
    use LogicalTypeId as L;
    matches!(
        ty.id(),
        L::Boolean
            | L::SmallInt
            | L::Integer
            | L::BigInt
            | L::Double
            | L::Float
            | L::Decimal
            | L::Varchar
            | L::Date
            | L::Time
            | L::Timestamp
            | L::TimestampTz
            | L::Uuid
    )
}
