//! Statistics of functions that return a part of a string or change its case (DuckDB's
//! `PropagateStringSliceStats`, `SubstringPropagateStats`, `LeftPropagateStats`,
//! `ArraySlicePropagateStats`, `CaseConvertPropagateStats` and `RepeatStringStats`).

use roastedduck_function::FunctionState;
use roastedduck_planner::expression::BoundFunctionExpression;
use roastedduck_planner::{Expression, ExpressionKind};
use roastedduck_storage::statistics::{BaseStatistics, MAX_STRING_MINMAX_SIZE, StringStatsType};
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, Value, Vector};

/// The statistics of a slice of, or a case conversion of, the VARCHAR that `children[0]`
/// describes; `None` if `expression` is no such call or nothing is known.
pub(super) fn propagate(expression: &Expression, children: &[BaseStatistics]) -> Option<BaseStatistics> {
    let ExpressionKind::Function(call) = &expression.kind else {
        return None;
    };
    let input = children.first()?;
    let ty = &expression.return_type;
    if ty.id() != input.logical_type().id()
        || !(ty.id() == LogicalTypeId::Varchar
            || ty.id() == LogicalTypeId::Blob && call.function.name == "repeat")
    {
        return None;
    }
    match &*call.function.name {
        b"substring" | b"substr" => substring(call, ty, children),
        b"substring_grapheme" => {
            let strings = input.string()?;
            strings.has_max_string_length.then(|| {
                let mut result = BaseStatistics::create_unknown(ty.clone());
                set_max_length(&mut result, strings.max_string_length);
                set_strict_validity(&mut result, children);
                result
            })
        }
        b"left" => {
            // A negative length counts from the end of each string.
            let length = u32::try_from(constant_i64(call.children.get(1)?)?).ok()?;
            slice(ty, input, 0, Some(length as usize))
        }
        b"array_slice" | b"list_slice" => array_slice(call, ty, input),
        b"lower" | b"upper" | b"lcase" | b"ucase" => case_conversion(call, ty, input),
        b"repeat" => {
            // `RepeatStringStats`.
            let strings = input.string()?;
            let count = u32::try_from(constant_i64(call.children.get(1)?)?.max(0)).ok()?;
            let length = strings
                .has_max_string_length
                .then(|| strings.max_string_length.checked_mul(count))??;
            let mut result = BaseStatistics::create_unknown(ty.clone());
            set_max_length(&mut result, length);
            set_strict_validity(&mut result, children);
            Some(result)
        }
        _ => None,
    }
}

fn constant_i64(expression: &Expression) -> Option<i64> {
    i64::try_from(expression.as_constant()?.as_i128()?).ok()
}

fn set_max_length(stats: &mut BaseStatistics, length: u32) {
    if let Some(strings) = stats.string_mut() {
        strings.has_max_string_length = true;
        strings.max_string_length = length;
    }
}

/// The validity of a function that is NULL if an argument is (DuckDB's
/// `PropagateStrictFunctionValidity`).
fn set_strict_validity(result: &mut BaseStatistics, children: &[BaseStatistics]) {
    result.set_validity(
        children.iter().any(BaseStatistics::can_have_null),
        children.iter().all(BaseStatistics::can_have_no_null),
    );
}

/// How many bytes the first `characters` characters of `value` take, or all of `value` with
/// `false` if it has fewer; `None` if they are no valid UTF-8, as at the end of a truncated
/// bound.
fn prefix_length(value: &[u8], characters: usize) -> Option<(usize, bool)> {
    let valid = match std::str::from_utf8(value) {
        Ok(text) => text,
        Err(error) => std::str::from_utf8(&value[..error.valid_up_to()]).ok()?,
    };
    match valid.char_indices().nth(characters) {
        Some((length, _)) => Some((length, true)),
        None if valid.chars().count() == characters => Some((valid.len(), true)),
        None if valid.len() == value.len() => Some((value.len(), false)),
        None => None,
    }
}

/// The statistics of `count` characters from character `start` on. Leaving out a prefix that
/// all strings share keeps their order (`PropagateStringSliceStats`).
fn slice(
    ty: &LogicalType,
    input: &BaseStatistics,
    start: usize,
    count: Option<usize>,
) -> Option<BaseStatistics> {
    let strings = input.string()?;
    let (min, max) = (strings.min()?, strings.max()?);
    let (skipped, true) = prefix_length(min, start)? else {
        return None;
    };
    if max.get(..skipped)? != &min[..skipped] {
        return None;
    }
    let bound = |value: &'_ [u8]| -> Option<Vec<u8>> {
        let rest = &value[skipped..];
        let length = match count {
            Some(count) => prefix_length(rest, count)?.0,
            None => rest.len(),
        };
        Some(rest[..length].to_vec())
    };
    let (low, high) = (bound(min)?, bound(max)?);
    let mut result = BaseStatistics::create_unknown(ty.clone());
    let output = result.string_mut()?;
    output.set_min(&low, strings.min_type());
    output.set_max(&high, strings.max_type());
    result.set_validity(input.can_have_null(), input.can_have_no_null());
    Some(result)
}

/// `SubstringStatsFromSharedPrefix`.
fn substring(
    call: &BoundFunctionExpression,
    ty: &LogicalType,
    children: &[BaseStatistics],
) -> Option<BaseStatistics> {
    let input = children.first()?;
    let strings = input.string()?;
    let parameters = substring_parameters(call);
    let mut result = parameters.and_then(|(start, count)| slice(ty, input, start, count));
    let counted = parameters.and_then(|(_, count)| {
        let bytes_per_character = if strings.has_unicode { 4 } else { 1 };
        u32::try_from(count?).ok()?.checked_mul(bytes_per_character)
    });
    let known = strings.has_max_string_length.then_some(strings.max_string_length);
    if let Some(length) = counted.into_iter().chain(known).min() {
        set_max_length(
            result.get_or_insert_with(|| BaseStatistics::create_unknown(ty.clone())),
            length,
        );
    }
    let mut result = result?;
    set_strict_validity(&mut result, children);
    Some(result)
}

/// The first character, from 0, and the length of a substring with constant positive
/// positions (`TryGetSubstringStatsParameters`).
fn substring_parameters(call: &BoundFunctionExpression) -> Option<(usize, Option<usize>)> {
    let mut offset = constant_i64(call.children.get(1)?)?;
    let mut count = match call.children.get(2) {
        Some(length) => Some(
            u32::try_from(constant_i64(length)?)
                .ok()
                .filter(|&length| length > 0)? as usize,
        ),
        None => None,
    };
    if offset == 0 {
        // Position 0 is an empty place before the first character.
        count = Some(count.filter(|&count| count > 1)? - 1);
        offset = 1;
    }
    Some((usize::try_from(offset - 1).ok()?, count))
}

/// `ArraySlicePropagateStats`: `string[begin:end]`, where an open end is an empty list.
fn array_slice(
    call: &BoundFunctionExpression,
    ty: &LogicalType,
    input: &BaseStatistics,
) -> Option<BaseStatistics> {
    let [_, begin, end] = call.children.as_slice() else {
        return None;
    };
    let index = |bound: &Expression| -> Option<Option<usize>> {
        if bound.return_type.id() == LogicalTypeId::List {
            return Some(None);
        }
        Some(Some(usize::try_from(constant_i64(bound)?).ok()?))
    };
    let start = index(begin)?.unwrap_or(0).saturating_sub(1);
    let count = index(end)?.map(|end| end.saturating_sub(start));
    slice(ty, input, start, count)
}

/// `CaseConvertPropagateStats`: conversion keeps neither the order nor the length of strings,
/// but it does keep a shared prefix.
fn case_conversion(
    call: &BoundFunctionExpression,
    ty: &LogicalType,
    input: &BaseStatistics,
) -> Option<BaseStatistics> {
    let strings = input.string()?;
    let mut result = BaseStatistics::create_unknown(ty.clone());
    result.set_validity(input.can_have_null(), input.can_have_no_null());
    let (Some(min), Some(max)) = (strings.min(), strings.max()) else {
        return Some(result);
    };
    let is_exact = strings.constant().is_some();
    let shared = if is_exact {
        min
    } else {
        let shared = min.iter().zip(max).take_while(|(a, b)| a == b).count();
        let shared = &min[..shared];
        &shared[..std::str::from_utf8(shared).map_or_else(|error| error.valid_up_to(), str::len)]
    };
    if shared.is_empty() && !is_exact {
        return Some(result);
    }
    let Some(mut converted) = convert(call, shared) else {
        return Some(result);
    };
    let bound = if is_exact && converted.len() <= MAX_STRING_MINMAX_SIZE {
        StringStatsType::ExactStats
    } else {
        StringStatsType::TruncatedStats
    };
    converted.truncate(MAX_STRING_MINMAX_SIZE);
    let output = result.string_mut()?;
    output.set_min(&converted, bound);
    output.set_max(&converted, bound);
    Some(result)
}

/// The function of `call` applied to `text`.
fn convert(call: &BoundFunctionExpression, text: &[u8]) -> Option<Vec<u8>> {
    let input = DataChunk::new(vec![Vector::constant(&Value::try_varchar(text).ok()?).ok()?], 1);
    let mut state = FunctionState {
        bind_data: call.bind_info.clone(),
        ..FunctionState::default()
    };
    let mut output = Vector::flat(LogicalType::VARCHAR, 1);
    (call.function.kernel)(&input, &mut state, &mut output).ok()?;
    Some(output.get_value(0).as_bytes()?.to_vec())
}
