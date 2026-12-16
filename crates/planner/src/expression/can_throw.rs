//! Whether an expression can raise an error (DuckDB's `Expression::CanThrow`), shared by
//! decorrelation and the optimizer.

use roastedduck_types::{LogicalType, LogicalTypeId};

use super::{BoundFunctionExpression, Expression, ExpressionKind};

/// The built-in scalar functions DuckDB 2.0.1 marks as able to raise runtime errors
/// (`SetFallible` / `FunctionErrors::CAN_THROW_RUNTIME_ERROR`), by name: arithmetic
/// (overflow, division by zero), math functions with restricted domains, list access and
/// lambdas, date parts and construction, string slicing, regular expressions, `LIKE` with
/// an escape, encodings, and the like. A name whose overloads differ counts as fallible.
/// Sorted for binary search.
const FALLIBLE_FUNCTIONS: &[&str] = &[
    "!__postfix",
    "%",
    "&",
    "*",
    "**",
    "+",
    "-",
    "/",
    "//",
    "<->",
    "<<",
    ">>",
    "@",
    "__internal_barrier",
    "abs",
    "acos",
    "add",
    "aggregate",
    "apply",
    "array_aggr",
    "array_aggregate",
    "array_apply",
    "array_cosine_distance",
    "array_cosine_similarity",
    "array_cross_product",
    "array_distance",
    "array_dot_product",
    "array_filter",
    "array_inner_product",
    "array_length",
    "array_negative_dot_product",
    "array_negative_inner_product",
    "array_reduce",
    "array_resize",
    "array_select",
    "array_slice",
    "array_transform",
    "array_value",
    "array_where",
    "asin",
    "atanh",
    "bar",
    "base64",
    "binom",
    "bitstring",
    "century",
    "chr",
    "cos",
    "cot",
    "currval",
    "date_diff",
    "date_part",
    "date_sub",
    "date_trunc",
    "datediff",
    "datepart",
    "datesub",
    "datetrunc",
    "day",
    "dayofmonth",
    "dayofweek",
    "dayofyear",
    "decade",
    "decode",
    "divide",
    "encode",
    "epoch_ms",
    "epoch_ns",
    "epoch_us",
    "era",
    "error",
    "factorial",
    "fdiv",
    "filter",
    "fmod",
    "format",
    "from_base64",
    "from_binary",
    "from_hex",
    "gamma",
    "gcd",
    "generate_series",
    "get_bit",
    "greatest_common_divisor",
    "hamming",
    "ilike_escape",
    "invoke",
    "isodow",
    "isoyear",
    "jaccard",
    "last_day",
    "lcm",
    "least_common_multiple",
    "left",
    "left_grapheme",
    "lgamma",
    "like_escape",
    "list_aggr",
    "list_aggregate",
    "list_apply",
    "list_cosine_distance",
    "list_cosine_similarity",
    "list_distance",
    "list_dot_product",
    "list_element",
    "list_extract",
    "list_filter",
    "list_inner_product",
    "list_negative_dot_product",
    "list_negative_inner_product",
    "list_reduce",
    "list_resize",
    "list_select",
    "list_slice",
    "list_transform",
    "list_where",
    "ln",
    "log",
    "log10",
    "log2",
    "lpad",
    "make_date",
    "make_time",
    "make_timestamp",
    "make_timestamp_ms",
    "make_timestamp_ns",
    "map",
    "map_from_entries",
    "map_keys",
    "map_values",
    "millennium",
    "mismatches",
    "mod",
    "month",
    "multiply",
    "nextval",
    "not_ilike_escape",
    "not_like_escape",
    "parse_formatted_bytes",
    "path_join",
    "pow",
    "power",
    "printf",
    "quarter",
    "range",
    "reduce",
    "regexp_extract",
    "regexp_extract_all",
    "regexp_full_match",
    "regexp_matches",
    "regexp_replace",
    "regexp_split_to_array",
    "repeat",
    "right",
    "right_grapheme",
    "rpad",
    "set_bit",
    "setseed",
    "setval",
    "sin",
    "sqrt",
    "st_geomfromwkb",
    "str_split_regex",
    "strftime",
    "string_split_regex",
    "strptime",
    "substr",
    "substring",
    "substring_grapheme",
    "subtract",
    "tan",
    "time_bucket",
    "timezone",
    "timezone_hour",
    "timezone_minute",
    "to_base",
    "to_base64",
    "to_days",
    "to_hours",
    "to_microseconds",
    "to_milliseconds",
    "to_minutes",
    "to_seconds",
    "to_timestamp",
    "to_weeks",
    "translate",
    "unbin",
    "unhex",
    "url_decode",
    "uuid_extract_timestamp",
    "week",
    "weekday",
    "weekofyear",
    "write_log",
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

