//! Whether an expression can raise an error (DuckDB's `Expression::CanThrow`), shared by
//! decorrelation and the optimizer.

use roastedduck_types::{LogicalType, LogicalTypeId};

use super::{BoundFunctionExpression, Expression, ExpressionKind};

/// The built-in scalar functions DuckDB marks as able to raise runtime errors
/// (`SetFallible` / `FunctionErrors::CAN_THROW_RUNTIME_ERROR`), by name: arithmetic
/// (overflow, division by zero), math functions with restricted domains, list access,
/// date parts and construction, encodings, and the like. Sorted for binary search.
const FALLIBLE_FUNCTIONS: &[&str] = &[
    "!__postfix",
    "%",
    "&",
    "*",
    "+",
    "-",
    "/",
    "//",
    "<->",
    "<<",
    ">>",
    "__internal_barrier",
    "acos",
    "add",
    "aggregate",
    "array_aggr",
    "array_aggregate",
    "array_cosine_distance",
    "array_cosine_similarity",
    "array_cross_product",
    "array_distance",
    "array_dot_product",
    "array_inner_product",
    "array_length",
    "array_negative_dot_product",
    "array_negative_inner_product",
    "array_resize",
    "array_slice",
    "asin",
    "atanh",
    "base64",
    "bitstring",
    "century",
    "cos",
    "cot",
    "currval",
    "date_part",
    "date_trunc",
    "datepart",
    "datetrunc",
    "day",
    "dayofmonth",
    "dayofweek",
    "dayofyear",
    "decade",
    "decode",
    "divide",
    "encode",
    "era",
    "error",
    "factorial",
    "fdiv",
    "fmod",
    "format",
    "from_base64",
    "from_binary",
    "from_hex",
    "gamma",
    "generate_series",
    "get_bit",
    "isodow",
    "isoyear",
    "lcm",
    "least_common_multiple",
    "lgamma",
    "list_aggr",
    "list_aggregate",
    "list_cosine_distance",
    "list_cosine_similarity",
    "list_distance",
    "list_dot_product",
    "list_element",
    "list_extract",
    "list_inner_product",
    "list_negative_dot_product",
    "list_negative_inner_product",
    "list_resize",
    "list_slice",
    "ln",
    "log",
    "log10",
    "log2",
    "lpad",
    "make_date",
    "make_time",
    "make_timestamp",
    "map",
    "map_from_entries",
    "map_keys",
    "map_values",
    "millennium",
    "mod",
    "month",
    "multiply",
    "nextval",
    "printf",
    "quarter",
    "range",
    "regexp_matches",
    "repeat",
    "rpad",
    "set_bit",
    "setseed",
    "sin",
    "sqrt",
    "strftime",
    "strptime",
    "subtract",
    "tan",
    "time_bucket",
    "timezone",
    "timezone_hour",
    "timezone_minute",
    "to_base64",
    "to_days",
    "to_hours",
    "to_microseconds",
    "to_milliseconds",
    "to_minutes",
    "to_seconds",
    "to_weeks",
    "unbin",
    "unhex",
    "url_decode",
    "week",
    "weekday",
    "weekofyear",
    "xor",
    "year",
    "yearweek",
    "|",
    "~",
];

/// Whether evaluating the expression can raise an error (DuckDB's `Expression::CanThrow`).
pub fn can_throw(expression: &Expression) -> bool {
    match &expression.kind {
        ExpressionKind::Function(function) if function_can_throw(function) => return true,
        ExpressionKind::Cast(cast) => {
            let child_type = &cast.child.return_type;
            let target = &expression.return_type;
            // DuckDB compares with `LogicalType(child_type.id())`, a type without
            // parameters: a cast to a type with parameters (DECIMAL, VARIANT, nested
            // types, ...) never counts as throwing here.
            if target.id() != child_type.id()
                && LogicalType::force_max_logical_type(target, child_type)
                    == LogicalType::simple(child_type.id())
            {
                return true;
            }
            if is_json(target) && !is_json(child_type) {
                return true;
            }
        }
        _ => {}
    }
    expression.children().into_iter().any(can_throw)
}

/// Whether a type is `JSON` (VARCHAR aliased as JSON, DuckDB's `IsJSONType`).
fn is_json(ty: &LogicalType) -> bool {
    ty.id() == LogicalTypeId::Varchar && ty.alias().is_some_and(|alias| alias == "JSON")
}

fn function_can_throw(function: &BoundFunctionExpression) -> bool {
    FALLIBLE_FUNCTIONS
        .binary_search_by(|name| name.as_bytes().cmp(function.function.name.as_bytes()))
        .is_ok()
}

