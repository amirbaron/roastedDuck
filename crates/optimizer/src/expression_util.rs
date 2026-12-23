//! Helpers on bound expressions that the passes share (DuckDB's `ExpressionIterator`
//! utilities, `BoundCastExpression::CastIsInvertible`, `Expression::CanThrow`, ...).

use std::cmp::Ordering;

use roastedduck_ast::ExpressionType;
use roastedduck_common::{Error, Result};
use roastedduck_function::StructExtractBindData;
use roastedduck_function::cast::ValueCast;
use roastedduck_planner::expression::{BoundColumnRefExpression, BoundFunctionExpression};
use roastedduck_planner::{ClientContext, ColumnBinding, Expression, ExpressionKind};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

/// Calls `callback` on every column reference in `expression` (DuckDB's
/// `ExpressionIterator::VisitExpression<BoundColumnRefExpression>`).
pub fn visit_column_refs(expression: &Expression, callback: &mut impl FnMut(&BoundColumnRefExpression)) {
    if let ExpressionKind::ColumnRef(column) = &expression.kind {
        callback(column);
        return;
    }
    for child in expression.children() {
        visit_column_refs(child, callback);
    }
}

/// The field a call reads if it is the engine's own access to a field: only that has this bind data,
/// while another function may have its name.
pub fn struct_field(function: &BoundFunctionExpression) -> Option<usize> {
    let data = function.bind_info.as_ref()?.as_any();
    Some(data.downcast_ref::<StructExtractBindData>()?.0)
}

/// Replaces every column reference for which `replace` returns an expression (DuckDB's
/// `ExpressionIterator::VisitExpressionMutable<BoundColumnRefExpression>`).
pub fn replace_column_refs(
    expression: &mut Expression,
    replace: &mut impl FnMut(&Expression) -> Option<Expression>,
) {
    if matches!(expression.kind, ExpressionKind::ColumnRef(_)) {
        if let Some(replacement) = replace(expression) {
            *expression = replacement;
        }
        return;
    }
    expression.for_each_child_mut(|child| replace_column_refs(child, replace));
}

/// The column bindings an expression references, in order of appearance (DuckDB's
/// `ColumnLifetimeAnalyzer::ExtractColumnBindings` / `ExtractFilterBindings`).
pub fn column_bindings(expression: &Expression) -> Vec<ColumnBinding> {
    let mut bindings = Vec::new();
    visit_column_refs(expression, &mut |column| bindings.push(column.binding));
    bindings
}

/// The table indexes an expression references (DuckDB's `LogicalJoin::GetExpressionBindings`).
pub fn table_indexes(expression: &Expression) -> Vec<u64> {
    let mut tables: Vec<u64> = Vec::new();
    visit_column_refs(expression, &mut |column| {
        if !tables.contains(&column.binding.table_index) {
            tables.push(column.binding.table_index);
        }
    });
    tables
}

/// Calls `callback` on `expression` and every expression below it, parents first
/// (DuckDB's `ExpressionIterator::EnumerateExpression`).
pub fn enumerate_expression(expression: &Expression, callback: &mut impl FnMut(&Expression)) {
    callback(expression);
    for child in expression.children() {
        enumerate_expression(child, callback);
    }
}

/// The comparison with its sides swapped (DuckDB's `FlipComparisonExpression`).
pub fn flip_comparison(expression_type: ExpressionType) -> ExpressionType {
    use ExpressionType as E;
    match expression_type {
        E::CompareLessthan => E::CompareGreaterthan,
        E::CompareGreaterthan => E::CompareLessthan,
        E::CompareLessthanorequalto => E::CompareGreaterthanorequalto,
        E::CompareGreaterthanorequalto => E::CompareLessthanorequalto,
        other => other,
    }
}

/// Whether an expression type is one of the six basic comparisons or `[NOT] DISTINCT FROM`.
pub const fn is_comparison(expression_type: ExpressionType) -> bool {
    use ExpressionType as E;
    matches!(
        expression_type,
        E::CompareEqual
            | E::CompareNotequal
            | E::CompareLessthan
            | E::CompareGreaterthan
            | E::CompareLessthanorequalto
            | E::CompareGreaterthanorequalto
            | E::CompareDistinctFrom
            | E::CompareNotDistinctFrom
    )
}

/// The width and scale of a numeric type as a decimal (DuckDB's
/// `LogicalType::GetDecimalProperties`).
pub fn decimal_properties(ty: &LogicalType) -> Option<(u8, u8)> {
    use LogicalTypeId as T;
    Some(match ty.id() {
        T::Boolean => (1, 0),
        T::TinyInt | T::UTinyInt => (3, 0),
        T::SmallInt | T::USmallInt => (5, 0),
        T::Integer | T::UInteger => (10, 0),
        T::BigInt => (19, 0),
        T::UBigInt => (20, 0),
        T::HugeInt => (38, 0),
        T::UHugeInt => (39, 0),
        T::Decimal => return ty.decimal_properties(),
        _ => return None,
    })
}

pub use roastedduck_planner::expression::can_throw;
/// Whether casting from `source` to `target` and back gives the original value (DuckDB
/// 2.0.1's `BoundCastExpression::CastIsInvertible`).
pub use roastedduck_planner::expression::cast_is_invertible;

/// The value of a foldable expression, or `None` if evaluating it fails (DuckDB's
/// `ExpressionExecutor::TryEvaluateScalar`).
pub fn try_evaluate_scalar(context: &ClientContext, expression: &Expression) -> Option<Value> {
    context.evaluator.evaluate_scalar(expression).ok()
}

/// The value of a foldable expression (DuckDB's `ExpressionExecutor::EvaluateScalar`).
pub fn evaluate_scalar(context: &ClientContext, expression: &Expression) -> Result<Value> {
    context.evaluator.evaluate_scalar(expression)
}

/// Compares two values like DuckDB's `Value` comparison operators: values of different
/// types are compared at their common type.
pub fn compare_values(left: &Value, right: &Value) -> Option<Ordering> {
    if left.logical_type() == right.logical_type() {
        return left.compare_not_distinct(right);
    }
    let common = LogicalType::force_max_logical_type(left.logical_type(), right.logical_type());
    let left = left.default_cast_as(&common).ok()?;
    let right = right.default_cast_as(&common).ok()?;
    left.compare_not_distinct(&right)
}

/// A boolean constant's value, NULL as `None` (DuckDB's `BooleanValue::Get` after a
/// `DefaultCastAs(BOOLEAN)`).
pub fn boolean_value(value: &Value) -> Result<Option<bool>> {
    if value.is_null() {
        return Ok(None);
    }
    let cast = value.default_cast_as(&LogicalType::BOOLEAN)?;
    if cast.is_null() {
        return Ok(None);
    }
    cast.as_bool()
        .map(Some)
        .ok_or_else(|| Error::internal("boolean value expected"))
}

/// `constant_or_null(value, children...)`: `value` unless one of `children` is NULL
/// (DuckDB's `ExpressionRewriter::ConstantOrNull`).
pub fn constant_or_null(
    context: &ClientContext,
    children: Vec<Expression>,
    value: Value,
) -> Result<Expression> {
    let ty = value.logical_type().clone();
    let mut arguments = Vec::with_capacity(children.len() + 1);
    arguments.push(Expression::constant(value));
    arguments.extend(children);
    let mut result = crate::optimizer::bind_scalar_function(context, "constant_or_null", arguments, false)?;
    if let ExpressionKind::Function(function) = &mut result.kind {
        // DuckDB builds the call from `ConstantOrNullFun::GetFunction()` with the value's
        // type as its first argument and result.
        let function = &mut function.function;
        function.clear_catalog_entry();
        function.arguments = vec![ty.clone(), LogicalType::ANY];
        function.return_type = ty;
    }
    Ok(result)
}
