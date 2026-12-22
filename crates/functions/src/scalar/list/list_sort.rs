//! `list_sort`/`array_sort`, `list_reverse_sort`/`array_reverse_sort` and
//! `list_grade_up`/`array_grade_up`/`grade_up` (DuckDB's `list_sort.cpp`).

use std::any::Any;
use std::borrow::Cow;
use std::sync::Arc;

use roastedduck_common::string_util::{candidates_message, top_n_jaro_winkler};
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::{BindInput, FunctionData, FunctionState, ScalarFunction, ScalarFunctionSet};
use roastedduck_row::sort::{NullOrder, OrderModifiers, OrderType, SortKeyBuffer, create_sort_keys};
use roastedduck_types::kernels::scatter;
use roastedduck_types::{DataChunk, Interval, ListEntry, LogicalType, LogicalTypeId, TimeTz, Vector};

use crate::scalar::executor::{addressable, unary};
use crate::scalar::nested::{ListInput, all_constant, list_child_type};

/// The values the elements sort by. 2.0.1's `ListSortBindData` pushes the element type's
/// collation onto the sort key (`ExpressionBinder::PushCollation`, duckdb#25108): INTERVALs
/// sort normalized (`normalized_interval`) and TIME WITH TIME ZONE by
/// `timetz_byte_comparable`, like ORDER BY; the sorted values themselves are unchanged.
fn collated_sort_input(child: &Vector, size: usize) -> Result<Cow<'_, Vector>> {
    let chunk = || DataChunk::new(vec![child.clone()], size);
    match child.logical_type().id() {
        LogicalTypeId::Interval => {
            let mut out = Vector::flat(LogicalType::INTERVAL, size.max(1));
            unary::<Interval, Interval>(&chunk(), &mut out, |interval, value| {
                *value = interval.normalize();
                Ok(true)
            })?;
            Ok(Cow::Owned(out))
        }
        LogicalTypeId::TimeTz => {
            let mut out = Vector::flat(LogicalType::UBIGINT, size.max(1));
            unary::<TimeTz, u64>(&chunk(), &mut out, |time, value| {
                *value = time.sort_key();
                Ok(true)
            })?;
            Ok(Cow::Owned(out))
        }
        _ => Ok(Cow::Borrowed(child)),
    }
}

type BindResult = Result<Option<Arc<dyn FunctionData>>>;

/// How a list is sorted.
#[derive(Clone, Copy, Debug)]
struct SortBindData {
    order: OrderType,
    nulls: NullOrder,
    grade_up: bool,
}

impl FunctionData for SortBindData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// DuckDB's `StringUtil::StringToEnum` failure.
fn enum_error(value: &str, name: &str, candidates: &[&str]) -> Error {
    let candidates: Vec<String> = candidates.iter().map(|&c| c.to_owned()).collect();
    let message = candidates_message(&top_n_jaro_winkler(&candidates, value), "Candidates");
    Error::new(
        ErrorKind::NotImplemented,
        format!("Enum value: unrecognized value \"{value}\" for enum \"{name}\"\n{message}"),
    )
}

/// The constant text of a sorting argument (DuckDB's `GetOrder`), uppercased.
fn order_text(function: &ScalarFunction, input: &BindInput<'_>, index: usize, parameter: &str) -> Result<String> {
    let value = input.required_constant(&function.name, index, parameter)?;
    let text = if value.is_null() {
        "NULL".to_owned()
    } else {
        crate::values::as_text(value)?
    };
    Ok(text.to_uppercase())
}

/// `EnumUtil::FromString<OrderType>`; `None` is `ORDER_DEFAULT`.
fn parse_order(text: &str) -> Result<Option<OrderType>> {
    const NAMES: [&str; 7] = [
        "INVALID",
        "ORDER_DEFAULT",
        "DEFAULT",
        "ASCENDING",
        "ASC",
        "DESCENDING",
        "DESC",
    ];
    match text {
        "ORDER_DEFAULT" | "DEFAULT" => Ok(None),
        "ASCENDING" | "ASC" => Ok(Some(OrderType::Ascending)),
        "DESCENDING" | "DESC" => Ok(Some(OrderType::Descending)),
        _ => Err(enum_error(text, "OrderType", &NAMES)),
    }
}

/// `EnumUtil::FromString<OrderByNullType>`; `None` is `ORDER_DEFAULT`.
fn parse_null_order(text: &str) -> Result<Option<NullOrder>> {
    const NAMES: [&str; 7] = [
        "INVALID",
        "ORDER_DEFAULT",
        "DEFAULT",
        "NULLS FIRST",
        "NULLS_FIRST",
        "NULLS LAST",
        "NULLS_LAST",
    ];
    match text {
        "ORDER_DEFAULT" | "DEFAULT" => Ok(None),
        "NULLS FIRST" | "NULLS_FIRST" => Ok(Some(NullOrder::NullsFirst)),
        "NULLS LAST" | "NULLS_LAST" => Ok(Some(NullOrder::NullsLast)),
        _ => Err(enum_error(text, "OrderByNullType", &NAMES)),
    }
}

/// The list argument type, with ARRAY cast to LIST (`AddArrayCastToList`).
fn list_argument(ty: &LogicalType) -> Result<LogicalType> {
    if ty.id() == LogicalTypeId::Array {
        return Ok(LogicalType::list(list_child_type(ty)?));
    }
    Ok(ty.clone())
}

/// The upper-cased text of setting `name`, if the connection has settings.
fn setting_text(input: &BindInput<'_>, name: &str) -> Result<Option<String>> {
    let Some(settings) = input.client.settings() else {
        return Ok(None);
    };
    let value = settings.current_setting(name)?;
    Ok(value.as_str().map(str::to_uppercase))
}

/// `DBConfig::ResolveOrder`: the `default_order` setting for `ORDER_DEFAULT`.
fn resolve_order(input: &BindInput<'_>, order: Option<OrderType>) -> Result<OrderType> {
    if let Some(order) = order {
        return Ok(order);
    }
    Ok(match setting_text(input, "default_order")?.as_deref() {
        Some("DESC" | "DESCENDING") => OrderType::Descending,
        _ => OrderType::Ascending,
    })
}

/// `DBConfig::ResolveNullOrder`: the `default_null_order` setting for `ORDER_DEFAULT`.
fn resolve_null_order(
    input: &BindInput<'_>,
    order: OrderType,
    nulls: Option<NullOrder>,
) -> Result<NullOrder> {
    if let Some(nulls) = nulls {
        return Ok(nulls);
    }
    let ascending = order == OrderType::Ascending;
    Ok(match setting_text(input, "default_null_order")?.as_deref() {
        Some("NULLS_FIRST" | "NULLS FIRST") => NullOrder::NullsFirst,
        Some("NULLS_FIRST_ON_ASC_LAST_ON_DESC") if ascending => NullOrder::NullsFirst,
        Some("NULLS_LAST_ON_ASC_FIRST_ON_DESC") if !ascending => NullOrder::NullsFirst,
        _ => NullOrder::NullsLast,
    })
}

/// DuckDB's `ListNormalSortBind`/`ListReverseSortBind`/`ListGradeUpBind`: unspecified
/// orders come from the `default_order` and `default_null_order` settings.
fn bind_sort(reverse: bool, grade_up: bool) -> impl Fn(&mut ScalarFunction, &BindInput<'_>) -> BindResult {
    move |function, input| {
        let (order_index, null_index) = if reverse {
            (None, Some(1))
        } else {
            (Some(1), Some(2))
        };
        let mut order = None;
        let mut nulls = None;
        if let Some(index) = order_index.filter(|&index| index < input.argument_types.len()) {
            order = parse_order(&order_text(function, input, index, "sort_order")?)?;
        }
        if let Some(index) = null_index.filter(|&index| index < input.argument_types.len()) {
            nulls = parse_null_order(&order_text(function, input, index, "null_order")?)?;
        }
        let mut order = resolve_order(input, order)?;
        if reverse {
            order = match order {
                OrderType::Ascending => OrderType::Descending,
                OrderType::Descending => OrderType::Ascending,
            };
        }
        let nulls = resolve_null_order(input, order, nulls)?;
        let ty = &input.argument_types[0];
        if ty.id() == LogicalTypeId::Unknown {
            function.arguments[0] = LogicalType::simple(LogicalTypeId::Unknown);
            function.return_type = LogicalType::SQLNULL;
        } else {
            let list = list_argument(ty)?;
            if list.id() != LogicalTypeId::List {
                let name = if grade_up { "list_grade_up" } else { "list_sort" };
                return Err(Error::binder(format!("{name} can only operate on LISTs")));
            }
            if let (Some(context), Some(child)) = (input.aggregates, list.child_type()) {
                function.derived_lambda = context.comparison_key(child)?;
            }
            function.arguments[0] = list.clone();
            function.return_type = if grade_up {
                LogicalType::list(LogicalType::BIGINT)
            } else {
                list
            };
        }
        Ok(Some(Arc::new(SortBindData {
            order,
            nulls,
            grade_up,
        })))
    }
}

/// For large lists, avoid following two offsets into the variable-size
/// key buffer on every comparison. Padding preserves prefix order. Compare
/// the full keys on ties, then the original positions to keep the sort stable.
fn sorted_positions(keys: &SortKeyBuffer, range: std::ops::Range<usize>, mut emit: impl FnMut(usize)) {
    if range.len() < 4096 {
        let mut children: Vec<_> = range.collect();
        children.sort_by(|&a, &b| keys.key(a).cmp(keys.key(b)));
        children.into_iter().for_each(emit);
        return;
    }
    let mut children: Vec<_> = range.map(|i| {
        let key = keys.key(i);
        let mut prefix = [0;8];
        let size = key.len().min(prefix.len());
        prefix[..size].copy_from_slice(&key[..size]);
        (u64::from_be_bytes(prefix),i)
    }).collect();
    children.sort_unstable_by(|&(left,a), &(right,b)| left.cmp(&right)
        .then_with(|| keys.key(a).cmp(keys.key(b)))
        .then_with(|| a.cmp(&b)));
    for (_, i) in children {
        emit(i);
    }
}


/// DuckDB's `ListSortFunction`: each list's elements are sorted by sort key (ties keep
/// their order); `list_grade_up` returns the 1-based source positions instead.
fn list_sort(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let data = *state
        .bind_data
        .as_ref()
        .and_then(|data| data.as_any().downcast_ref::<SortBindData>())
        .ok_or_else(|| Error::internal("list_sort without bind data"))?;
    if args.column(0).logical_type().id() == LogicalTypeId::SqlNull {
        *result = Vector::constant_null(result.logical_type().clone());
        return Ok(());
    }
    let count = args.len();
    let constant = all_constant(args.columns());
    let rows = if constant { 1 } else { count };
    let lists = addressable(args.column(0), count);
    let input = ListInput::new(&lists)?;
    let modifiers = [OrderModifiers::new(data.order, data.nulls)];
    let sort_input = match state.lambda.as_mut() {
        Some(key) if input.child_size > 0 => {
            let elements = DataChunk::new(vec![input.child.clone()], input.child_size);
            Cow::Owned(key.execute(&elements)?.flattened(input.child_size))
        }
        _ => collated_sort_input(input.child, input.child_size)?,
    };
    let keys = create_sort_keys(&[sort_input.as_ref()], &modifiers, input.child_size)?;
    let mut entries = Vec::with_capacity(rows);
    let mut nulls = Vec::new();
    let mut selection: Vec<Option<u32>> = Vec::new();
    let mut positions: Vec<i64> = Vec::new();
    let mut size = 0;
    for row in 0..rows {
        let Some(entry) = input.get(row) else {
            nulls.push(row);
            entries.push(ListEntry::new(size, 0));
            continue;
        };
        let (offset, length) = (entry.offset as usize, entry.length as usize);
        entries.push(ListEntry::new(size, length));
        size += length;
        let range = offset..offset + length;
        if data.grade_up {
            positions.reserve(length);
            sorted_positions(&keys, range, |i| positions.push((i - offset + 1) as i64));
        } else {
            selection.reserve(length);
            sorted_positions(&keys, range, |i| selection.push(Some(i as u32)));
        }
    }
    let child = if data.grade_up {
        let mut child = Vector::flat(LogicalType::BIGINT, size.max(1));
        child.reset_flat(size);
        child.values_mut::<i64>()[..size].copy_from_slice(&positions);
        child
    } else {
        let ty = list_child_type(result.logical_type())?;
        if size == 0 {
            Vector::flat(ty, 1)
        } else {
            // select_rows already produces a flat, owned vector.
            let sorted = input.child.select_rows(&selection);
            if ty.equals_including_collation(sorted.logical_type()) {
                sorted
            } else {
                let mut converted = Vector::flat(ty, size);
                let targets: Vec<u32> = (0..size as u32).collect();
                scatter(&sorted, &mut converted, &targets)?;
                converted
            }
        }
    };
    let mut output = Vector::flat(result.logical_type().clone(), rows.max(1));
    output.values_mut::<ListEntry>()[..rows].copy_from_slice(&entries);
    output.set_list_child(child, size);
    let validity = output.validity_mut();
    for row in nulls {
        validity.set_invalid(row, rows);
    }
    if constant {
        output.make_constant();
    }
    *result = output;
    Ok(())
}

fn sort_set(name: &str, reverse: bool, grade_up: bool) -> ScalarFunctionSet {
    let list = LogicalType::list(LogicalType::ANY);
    let mut set = ScalarFunctionSet::new(name);
    let result = if grade_up {
        LogicalType::list(LogicalType::BIGINT)
    } else {
        list.clone()
    };
    let arities = if reverse { 1..=2 } else { 1..=3 };
    for arity in arities {
        let mut arguments = vec![list.clone()];
        arguments.extend(std::iter::repeat_n(LogicalType::VARCHAR, arity - 1));
        set.add(
            ScalarFunction::new(name, arguments, result.clone(), list_sort)
                .with_bind(bind_sort(reverse, grade_up)),
        );
    }
    set
}

/// `list_sort`, `list_reverse_sort` and `list_grade_up`, with their aliases.
pub fn list_sort_functions() -> Vec<(ScalarFunctionSet, &'static [&'static str])> {
    vec![
        (sort_set("list_sort", false, false), &["array_sort"]),
        (
            sort_set("list_reverse_sort", true, false),
            &["array_reverse_sort"],
        ),
        (
            sort_set("list_grade_up", false, true),
            &["array_grade_up", "grade_up"],
        ),
    ]
}
