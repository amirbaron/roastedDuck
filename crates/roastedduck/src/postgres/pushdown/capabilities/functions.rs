//! The functions that Postgres has as well, or that can be written with what it has. Whether
//! that holds for a call can depend on the types of its arguments, which the writer looks at.
//!
//! Not among them:
//! - `//`: the division of two doubles does not round down.
//! - `reverse`: Postgres reverses code points and not graphemes.
//! - `regexp_*`: the languages differ.
//! - `mode`, `first`, `last`: these depend on the order of rows, or break ties differently.
use super::Server;

/// Functions whose results depend on how strings are ordered.
pub(in crate::postgres::pushdown) fn is_order_sensitive(name: &str) -> bool {
    matches!(
        name,
        "min"
            | "max"
            | "greatest"
            | "least"
            | "median"
            | "quantile"
            | "quantile_disc"
            | "quantile_cont"
            | "arg_min"
            | "arg_max"
            | "min_by"
            | "max_by"
    )
}

/// Aggregates that are window functions, too.
pub(in crate::postgres::pushdown) fn is_aggregate(name: &str) -> bool {
    matches!(
        name,
        "count"
            | "count_star"
            | "sum"
            | "avg"
            | "min"
            | "max"
            | "stddev"
            | "variance"
            | "stddev_pop"
            | "stddev_samp"
            | "var_pop"
            | "var_samp"
            | "bool_and"
            | "bool_or"
            | "string_agg"
            | "group_concat"
            | "listagg"
            | "array_agg"
            | "list"
            | "bit_and"
            | "bit_or"
            | "bit_xor"
            | "corr"
            | "covar_pop"
            | "covar_samp"
            | "regr_avgx"
            | "regr_avgy"
            | "regr_count"
            | "regr_intercept"
            | "regr_r2"
            | "regr_slope"
            | "regr_sxx"
            | "regr_sxy"
            | "regr_syy"
    )
}

/// Aggregates that become an expression, which cannot have a window.
pub(in crate::postgres::pushdown) fn is_rewritten_aggregate(name: &str) -> bool {
    is_quantile(name)
        || is_arg_extreme(name)
        || matches!(name, "count_if" | "countif" | "median" | "any_value")
}

pub(in crate::postgres::pushdown) fn is_quantile(name: &str) -> bool {
    matches!(name, "quantile" | "quantile_cont" | "quantile_disc")
}

pub(in crate::postgres::pushdown) fn is_arg_extreme(name: &str) -> bool {
    matches!(name, "arg_min" | "arg_max" | "min_by" | "max_by")
}

pub(in crate::postgres::pushdown) fn is_string_agg(name: &str) -> bool {
    matches!(name, "string_agg" | "group_concat" | "listagg")
}

pub(in crate::postgres::pushdown) fn is_array_agg(name: &str) -> bool {
    matches!(name, "array_agg" | "list")
}

pub(in crate::postgres::pushdown) fn supports_distinct(name: &str) -> bool {
    matches!(name, "count" | "sum" | "avg" | "min" | "max") || is_string_agg(name) || is_array_agg(name)
}

/// Whether an aggregate means the same with this number of arguments: `min(x, n)` is the list
/// of the `n` smallest values.
pub(in crate::postgres::pushdown) fn supports_argument_count(name: &str, count: usize) -> bool {
    let takes_one = is_array_agg(name)
        || matches!(
            name,
            "sum"
                | "avg"
                | "min"
                | "max"
                | "stddev"
                | "variance"
                | "stddev_pop"
                | "stddev_samp"
                | "var_pop"
                | "var_samp"
                | "bool_and"
                | "bool_or"
                | "bit_and"
                | "bit_or"
                | "bit_xor"
                | "median"
                | "any_value"
        );
    !takes_one || count == 1
}

pub(in crate::postgres::pushdown) fn is_window_function(name: &str) -> bool {
    matches!(
        name,
        "row_number"
            | "rank"
            | "dense_rank"
            | "rank_dense"
            | "percent_rank"
            | "cume_dist"
            | "ntile"
            | "lead"
            | "lag"
            | "first_value"
            | "last_value"
            | "nth_value"
    )
}

pub(in crate::postgres::pushdown) fn is_round(name: &str) -> bool {
    matches!(name, "round" | "round_even" | "roundbankers")
}

/// Functions that write strings in lower case to compare or return them.
fn maps_case(name: &str) -> bool {
    matches!(name, "lower" | "lcase" | "~~*" | "!~~*")
}

pub(in crate::postgres::pushdown) fn is_common_divisor(name: &str) -> bool {
    matches!(
        name,
        "gcd" | "lcm" | "greatest_common_divisor" | "least_common_multiple"
    )
}

/// The part of a date that the function `name` returns.
pub(in crate::postgres::pushdown) fn is_date_part(name: &str) -> bool {
    matches!(
        name,
        "year"
            | "month"
            | "day"
            | "dayofmonth"
            | "hour"
            | "minute"
            | "quarter"
            | "dayofweek"
            | "isodow"
            | "dayofyear"
            | "week"
            | "weekofyear"
    )
}

/// Whether the server's version of a function is as good as ours, for some arguments.
pub(in crate::postgres::pushdown) fn supports(server: &Server, name: &str) -> bool {
    if is_order_sensitive(name) && server.orders_differently() {
        return false;
    }
    // A database without a language only changes ASCII letters.
    if maps_case(name) && !server.maps_unicode_case {
        return false;
    }
    let since = match name {
        "sha256" => 11,
        "any_value" => 16,
        // `EXTRACT` returns an exact number since 14.
        "date_part" | "datepart" | "date_diff" | "datediff" | "epoch" | "epoch_ms" | "bit_xor" => 14,
        _ if is_common_divisor(name) => 13,
        _ => 0,
    };
    if server.version.before(since, 0) {
        return false;
    }
    is_scalar(name) || is_aggregate(name) || is_rewritten_aggregate(name)
}

pub(in crate::postgres::pushdown) fn is_math(name: &str) -> bool {
    is_round(name)
        || is_common_divisor(name)
        || matches!(
            name,
            "abs"
                | "ceil"
                | "ceiling"
                | "floor"
                | "trunc"
                | "sign"
                | "cbrt"
                | "sin"
                | "cos"
                | "tan"
                | "atan"
                | "atan2"
                | "degrees"
                | "radians"
                | "pi"
                | "sqrt"
                | "ln"
                | "log"
                | "log10"
                | "exp"
                | "pow"
                | "power"
                | "isnan"
                | "isinf"
                | "isfinite"
                | "xor"
        )
}

fn is_scalar(name: &str) -> bool {
    let operator = matches!(
        name,
        "+" | "-" | "*" | "/" | "%" | "||" | "~~" | "!~~" | "^" | "**" | "&" | "|" | "~" | "^@"
    );
    let string = matches!(
        name,
        "concat"
            | "concat_ws"
            | "length"
            | "len"
            | "char_length"
            | "character_length"
            | "strlen"
            | "octet_length"
            | "bit_length"
            | "trim"
            | "ltrim"
            | "rtrim"
            | "replace"
            | "left"
            | "right"
            | "lpad"
            | "rpad"
            | "substring"
            | "substr"
            | "strpos"
            | "instr"
            | "position"
            | "starts_with"
            | "prefix"
            | "md5"
            | "ascii"
            | "unicode"
            | "chr"
            | "repeat"
            | "translate"
            | "contains"
            | "ends_with"
            | "suffix"
            | "sha256"
    );
    let date = is_date_part(name)
        || matches!(
            name,
            "second"
                | "millisecond"
                | "microsecond"
                | "isoyear"
                | "decade"
                | "century"
                | "millennium"
                | "epoch"
                | "epoch_ms"
                | "date_part"
                | "datepart"
                | "date_trunc"
                | "datetrunc"
                | "date_diff"
                | "datediff"
                | "last_day"
                | "make_date"
                | "to_timestamp"
        );
    let other = matches!(
        name,
        "grouping" | "grouping_id" | "coalesce" | "nullif" | "ifnull" | "greatest" | "least"
    );
    operator || string || maps_case(name) || is_math(name) || date || other
}

/// Functions that are written depending on the types of their arguments. A statement that has
/// one cannot be promised to work before it is written.
pub(in crate::postgres::pushdown) fn depends_on_types(name: &str) -> bool {
    let independent = matches!(
        name,
        "+" | "-"
            | "*"
            | "~~"
            | "!~~"
            | "bit_length"
            | "trim"
            | "ltrim"
            | "rtrim"
            | "replace"
            | "left"
            | "right"
            | "lpad"
            | "rpad"
            | "substring"
            | "substr"
            | "strpos"
            | "instr"
            | "position"
            | "starts_with"
            | "prefix"
            | "md5"
            | "ascii"
            | "repeat"
            | "abs"
            | "ceil"
            | "ceiling"
            | "floor"
            | "trunc"
            | "sign"
            | "cbrt"
            | "sin"
            | "cos"
            | "tan"
            | "atan"
            | "atan2"
            | "degrees"
            | "radians"
            | "pi"
            | "grouping"
            | "grouping_id"
            | "coalesce"
            | "nullif"
            | "ifnull"
            | "greatest"
            | "least"
            | "count_if"
            | "countif"
            | "any_value"
    );
    let aggregate =
        is_aggregate(name) && !is_string_agg(name) && !is_array_agg(name) && !name.starts_with("bit_");
    !(independent || aggregate || is_window_function(name))
}
