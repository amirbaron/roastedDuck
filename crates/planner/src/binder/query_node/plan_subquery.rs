//! Planning subqueries used as expressions and LATERAL joins (DuckDB 2.0.1's
//! `plan_subquery.cpp`). Uncorrelated subqueries become cross products or MARK joins;
//! correlated ones become dependent joins, which the planner flattens afterwards
//! ([`crate::subquery::decorrelate_independent`]). The [`RecursiveDependentJoinPlanner`]
//! plans what binding left: subqueries in operator expressions and in join conditions.

use roastedduck_ast::{JoinType, SubqueryType};
use roastedduck_catalog::{CatalogType, EntryKind};
use roastedduck_common::{Error, Result};
use roastedduck_function::cast::ValueCast;
use roastedduck_types::{LogicalType, LogicalTypeId, PhysicalType, Value};

use crate::binder::tableref::{JoinSide, table_references};
use crate::binder::{BindScope, Binder, CorrelatedColumnInfo, CorrelatedColumns};
use crate::binding_rewrite::{BindingReplacementGraph, ColumnBindingRewrite};
use crate::collation_binding::push_collation;
use crate::context::ClientContext;
use crate::expression::{
    AggregateType, BoundCaseCheck, BoundCaseExpression, BoundSubqueryExpression, Expression, ExpressionKind,
};
use crate::function_binder::{FunctionBinder, add_cast_to_type};
use crate::operator::{
    BoundLimitNode, JoinCondition, LogicalAggregate, LogicalComparisonJoin, LogicalDependentJoin,
    LogicalKind, LogicalOperator,
};
use crate::{ColumnBinding, ExpressionType, LogicalOperatorType};

/// A built-in aggregate the planner adds itself (DuckDB's `GetBuiltinAggregateFunction`),
/// bound to `children`.
pub(crate) fn builtin_aggregate(
    context: &ClientContext,
    name: &str,
    children: Vec<Expression>,
) -> Result<Expression> {
    let entry = context
        .get_entry(
            "system",
            &roastedduck_ast::SchemaKey::main(),
            CatalogType::AggregateFunction,
            name,
            true,
        )?
        .ok_or_else(|| Error::not_implemented(format!("aggregate function {name}")))?;
    let EntryKind::AggregateFunction(functions) = &entry.entry.kind else {
        return Err(Error::internal(format!("{name} is not an aggregate function")));
    };
    let binder = FunctionBinder::new(context);
    let types = FunctionBinder::argument_types(&children);
    let mut function = binder.bind_aggregate_overload(functions, &types)??;
    // The function object itself, not its catalog entry's.
    function.clear_catalog_entry();
    binder.bind_aggregate_function(function, children, None, AggregateType::NonDistinct, None)
}

/// A built-in scalar function the planner adds itself (`error`, `row`).
pub(crate) fn builtin_scalar(
    context: &ClientContext,
    name: &str,
    children: Vec<Expression>,
) -> Result<Expression> {
    let entry = context
        .get_entry(
            "system",
            &roastedduck_ast::SchemaKey::main(),
            CatalogType::ScalarFunction,
            name,
            true,
        )?
        .ok_or_else(|| Error::not_implemented(format!("scalar function {name}")))?;
    let EntryKind::ScalarFunction(functions) = &entry.entry.kind else {
        return Err(Error::internal(format!("{name} is not a scalar function")));
    };
    // The function objects themselves, not their catalog entry's.
    let mut functions = functions.clone();
    for function in &mut functions.functions {
        function.clear_catalog_entry();
    }
    FunctionBinder::new(context)
        .bind_scalar_function(&functions, children, false)?
        .map_err(|error| error.error)
}

/// An aggregate operator without groups over `child`.
fn aggregate(
    binder: &Binder,
    aggregate_index: u64,
    expressions: Vec<Expression>,
    child: LogicalOperator,
) -> LogicalOperator {
    LogicalOperator::new(LogicalKind::Aggregate(Box::new(LogicalAggregate {
        group_index: binder.generate_table_index(),
        aggregate_index,
        groupings_index: u64::MAX,
        ..LogicalAggregate::default()
    })))
    .with_expressions(expressions)
    .with_children(vec![child])
}

fn case(when_expr: Expression, then_expr: Expression, else_expr: Expression) -> Expression {
    Expression::new(
        ExpressionType::CaseExpr,
        then_expr.return_type.clone(),
        ExpressionKind::Case(Box::new(BoundCaseExpression {
            case_checks: vec![BoundCaseCheck { when_expr, then_expr }],
            else_expr,
        })),
    )
}

fn is_null(child: Expression) -> Expression {
    Expression::operator(ExpressionType::OperatorIsNull, LogicalType::BOOLEAN, vec![child])
}

/// Replaces `root` by `f(root)`.
fn replace_root(
    root: &mut LogicalOperator,
    f: impl FnOnce(LogicalOperator) -> Result<LogicalOperator>,
) -> Result<()> {
    let placeholder = LogicalOperator::new(LogicalKind::DummyScan { table_index: 0 });
    let previous = std::mem::replace(root, placeholder);
    *root = f(previous)?;
    Ok(())
}

/// Whether the plan returns exactly one row (DuckDB 2.0.1's `PlanReturnsExactlyOneRow`):
/// an ungrouped aggregate, a dummy scan, or `LIMIT 1` / a projection over one.
fn plan_returns_exactly_one_row(op: &LogicalOperator) -> bool {
    match &op.kind {
        LogicalKind::Aggregate(aggregate) => {
            aggregate.groups.is_empty()
                && aggregate.grouping_sets.is_empty()
                && aggregate.grouping_functions.is_empty()
        }
        LogicalKind::DummyScan { .. } => true,
        LogicalKind::Limit { limit, offset, .. } => {
            if !matches!(limit, BoundLimitNode::ConstantValue(1)) {
                return false;
            }
            if !matches!(offset, BoundLimitNode::Unset | BoundLimitNode::ConstantValue(0)) {
                return false;
            }
            op.children.len() == 1 && plan_returns_exactly_one_row(&op.children[0])
        }
        LogicalKind::Projection { .. } => {
            op.children.len() == 1 && plan_returns_exactly_one_row(&op.children[0])
        }
        _ => false,
    }
}

/// DuckDB 2.0.1's `IsExtremumRewriteValid`: `x < ANY (...)` and the like over one column.
fn is_extremum_rewrite_valid(subquery: &BoundSubqueryExpression) -> bool {
    if subquery.children.len() != 1 || subquery.child_types.len() != 1 || subquery.child_targets.len() != 1 {
        return false;
    }
    matches!(
        subquery.comparison_type,
        ExpressionType::CompareGreaterthan
            | ExpressionType::CompareGreaterthanorequalto
            | ExpressionType::CompareLessthan
            | ExpressionType::CompareLessthanorequalto
    )
}

/// DuckDB 2.0.1's `PlanExtremumRewrite`: `x > ANY (SELECT y ...)` becomes a CASE over
/// `min(y)`, `count(*)` and `count(y)` of the subquery.
fn plan_extremum_rewrite(
    binder: &Binder,
    subquery: &mut BoundSubqueryExpression,
    plan: &mut LogicalOperator,
) -> Result<Expression> {
    let context = binder.context.clone();
    let child_type = subquery.child_types[0].clone();
    let plan_column = *plan
        .column_bindings()
        .first()
        .ok_or_else(|| Error::internal("ANY subquery without columns"))?;
    let column = Expression::column_ref("", child_type, plan_column, 0);
    // 1. MIN or MAX
    let comparison_type = subquery.comparison_type;
    let is_min = matches!(
        comparison_type,
        ExpressionType::CompareGreaterthan | ExpressionType::CompareGreaterthanorequalto
    );
    let compare_type = subquery.child_targets[0].clone();
    let mut extremum_child = column.copy();
    // The comparison may carry a collation the subquery column does not, and the extremum
    // is taken under it. BIT and VARIANT push their own collation in min/max.
    if !matches!(compare_type.id(), LogicalTypeId::Bit | LogicalTypeId::Variant) {
        extremum_child = push_collation(&context, extremum_child, &compare_type)?;
    }
    let extremum = builtin_aggregate(&context, if is_min { "min" } else { "max" }, vec![extremum_child])?;
    let extremum_type = extremum.return_type.clone();
    // 2. count_star = COUNT(*), 3. count_child = COUNT(child)
    let count_star = builtin_aggregate(&context, "count_star", Vec::new())?;
    let count_child = builtin_aggregate(&context, "count", vec![column.copy()])?;
    let aggregate_index = binder.generate_table_index();
    let input = std::mem::replace(
        plan,
        LogicalOperator::new(LogicalKind::DummyScan { table_index: 0 }),
    );
    *plan = aggregate(
        binder,
        aggregate_index,
        vec![extremum, count_star, count_child],
        input,
    );

    let count_star_ref =
        Expression::column_ref("", LogicalType::BIGINT, ColumnBinding::new(aggregate_index, 1), 0);
    let count_child_ref =
        Expression::column_ref("", LogicalType::BIGINT, ColumnBinding::new(aggregate_index, 2), 0);
    // The aggregate by the type it produces, not the subquery column's.
    let extremum_ref = Expression::column_ref("", extremum_type, ColumnBinding::new(aggregate_index, 0), 0);
    let x = subquery.children[0].clone();
    let false_value = || Expression::constant(Value::boolean(false));
    let null_value = || Expression::constant(Value::null(LogicalType::BOOLEAN));
    // 5. ELSE FALSE
    let mut current = false_value();
    // 4. WHEN count_star > count_child THEN NULL
    current = case(
        Expression::comparison(
            ExpressionType::CompareGreaterthan,
            count_star_ref.copy(),
            count_child_ref,
        ),
        null_value(),
        current,
    );
    // 3. WHEN X > MIN(Y) THEN TRUE
    let x_cast = add_cast_to_type(&context, x.copy(), &compare_type, false)?;
    let extremum_cast = add_cast_to_type(&context, extremum_ref, &compare_type, false)?;
    let x_op_extremum = Expression::comparison(
        comparison_type,
        push_collation(&context, x_cast, &compare_type)?,
        push_collation(&context, extremum_cast, &compare_type)?,
    );
    current = case(x_op_extremum, Expression::constant(Value::boolean(true)), current);
    // 2. WHEN X IS NULL THEN NULL
    current = case(is_null(x.copy()), null_value(), current);
    // 1. WHEN count_star == 0 THEN FALSE
    current = case(
        Expression::comparison(
            ExpressionType::CompareEqual,
            count_star_ref.copy(),
            Expression::constant(Value::bigint(0)),
        ),
        false_value(),
        current,
    );
    // 0. WHEN count_star IS NULL THEN FALSE (correlated empty groups)
    current = case(is_null(count_star_ref), false_value(), current);
    Ok(current)
}

fn is_multi_column_tuple(ty: &LogicalType) -> bool {
    ty.id() == LogicalTypeId::Tuple && ty.struct_children().is_some_and(|children| children.len() > 1)
}

/// DuckDB 2.0.1's `IsMultiColumnComparison`.
fn is_multi_column_comparison(subquery: &BoundSubqueryExpression) -> bool {
    if subquery.children.len() > 1 || subquery.child_types.len() > 1 {
        return true;
    }
    if subquery.comparison_type == ExpressionType::CompareEqual {
        // Equality on a tuple is one struct comparison.
        return false;
    }
    subquery
        .children
        .iter()
        .any(|child| is_multi_column_tuple(&child.return_type))
        || subquery.child_types.iter().any(is_multi_column_tuple)
}

/// DuckDB's `PlanUncorrelatedSubquery`.
fn plan_uncorrelated_subquery(
    binder: &Binder,
    subquery: &mut BoundSubqueryExpression,
    name: roastedduck_common::ByteString,
    return_type: LogicalType,
    root: &mut LogicalOperator,
    mut plan: LogicalOperator,
) -> Result<Expression> {
    let context = binder.context.clone();
    match subquery.subquery_type {
        SubqueryType::Exists => {
            // Only existence matters: LIMIT 1, then COUNT(*) = 1.
            let limit = LogicalOperator::new(LogicalKind::Limit {
                limit: BoundLimitNode::ConstantValue(1),
                offset: BoundLimitNode::Unset,
                unpruned_offset: None,
            })
            .with_children(vec![plan]);
            let count_star = builtin_aggregate(&context, "count_star", Vec::new())?;
            let count_type = count_star.return_type.clone();
            let aggregate_index = binder.generate_table_index();
            let plan = aggregate(binder, aggregate_index, vec![count_star], limit);
            let comparison = Expression::comparison(
                ExpressionType::CompareEqual,
                Expression::column_ref("", count_type.clone(), ColumnBinding::new(aggregate_index, 0), 0),
                Expression::constant(Value::integer(1).default_cast_as(&count_type)?),
            );
            let projection_index = binder.generate_table_index();
            let plan = LogicalOperator::projection(projection_index, vec![comparison], plan);
            replace_root(root, |root| Ok(LogicalOperator::cross_product(root, plan)))?;
            Ok(Expression::column_ref(
                name,
                LogicalType::BOOLEAN,
                ColumnBinding::new(projection_index, 0),
                0,
            ))
        }
        SubqueryType::Scalar => {
            let bindings = plan.column_bindings();
            let first_binding = *bindings
                .first()
                .ok_or_else(|| Error::internal("scalar subquery without columns"))?;
            if return_type.id() != LogicalTypeId::SqlNull && plan_returns_exactly_one_row(&plan) {
                // Exactly one row: no FIRST() aggregate needed.
                replace_root(root, |root| Ok(LogicalOperator::cross_product(root, plan)))?;
                return Ok(Expression::column_ref(name, return_type, first_binding, 0));
            }
            // The first row of the subquery (and an error if there are several).
            let table_index = first_binding.table_index;
            let error_on_multiple_rows = context.config.scalar_subquery_error_on_multiple_rows;
            let first_child =
                Expression::column_ref("", return_type.clone(), ColumnBinding::new(table_index, 0), 0);
            let mut expressions = vec![builtin_aggregate(&context, "first", vec![first_child])?];
            if error_on_multiple_rows {
                expressions.push(builtin_aggregate(&context, "count_star", Vec::new())?);
            }
            let first_type = expressions[0].return_type.clone();
            let count_type = expressions.get(1).map(|count| count.return_type.clone());
            let mut aggregate_index = binder.generate_table_index();
            let mut plan = aggregate(binder, aggregate_index, expressions, plan);
            if let Some(count_type) = count_type {
                let projection_index = binder.generate_table_index();
                let first_ref =
                    Expression::column_ref("", first_type.clone(), ColumnBinding::new(aggregate_index, 0), 0);
                let count_ref =
                    Expression::column_ref("", count_type, ColumnBinding::new(aggregate_index, 1), 0);
                let count_check = Expression::comparison(
                    ExpressionType::CompareGreaterthan,
                    count_ref,
                    Expression::constant(Value::bigint(1)),
                );
                let message = Value::varchar(
                    "More than one row returned by a subquery used as an expression - scalar subqueries can only \
                     return a single row.\n\nUse \"SET scalar_subquery_error_on_multiple_rows=false\" to revert to \
                     previous behavior of returning a random row.",
                );
                let mut error = builtin_scalar(&context, "error", vec![Expression::constant(message)])?;
                error.return_type = first_type;
                plan = LogicalOperator::projection(
                    projection_index,
                    vec![case(count_check, error, first_ref)],
                    plan,
                );
                aggregate_index = projection_index;
            }
            replace_root(root, |root| Ok(LogicalOperator::cross_product(root, plan)))?;
            Ok(Expression::column_ref(
                name,
                return_type,
                ColumnBinding::new(aggregate_index, 0),
                0,
            ))
        }
        _ => {
            if is_extremum_rewrite_valid(subquery) {
                let result = plan_extremum_rewrite(binder, subquery, &mut plan)?;
                replace_root(root, |root| Ok(LogicalOperator::cross_product(root, plan)))?;
                return Ok(result);
            }
            // ANY: a MARK join, giving TRUE, FALSE or NULL.
            let plan_columns = plan.column_bindings();
            let mark_index = binder.generate_table_index();
            let mut join =
                LogicalComparisonJoin::new(JoinType::Mark, LogicalOperatorType::LogicalComparisonJoin);
            join.mark_index = mark_index;
            let children = std::mem::take(&mut subquery.children);
            if children.len() == 1 && subquery.child_types.len() > 1 {
                // `(a, b) < ANY(...)`: compare structs built from the subquery columns.
                let mut struct_children = Vec::with_capacity(subquery.child_types.len());
                for (i, (child_type, compare_type)) in subquery
                    .child_types
                    .iter()
                    .zip(&subquery.child_targets)
                    .enumerate()
                {
                    let column = Expression::column_ref("", child_type.clone(), plan_columns[i], 0);
                    struct_children.push(add_cast_to_type(&context, column, compare_type, false)?);
                }
                let right = builtin_scalar(&context, "row", struct_children)?;
                let left = children
                    .into_iter()
                    .next()
                    .ok_or_else(|| Error::internal("ANY without a child"))?;
                let left_type = left.return_type.clone();
                let right_type = right.return_type.clone();
                join.conditions.push(JoinCondition {
                    left: push_collation(&context, left, &left_type)?,
                    right: push_collation(&context, right, &right_type)?,
                    comparison: subquery.comparison_type,
                });
            } else {
                for (i, left) in children.into_iter().enumerate() {
                    let child_type = &subquery.child_types[i];
                    let compare_type = &subquery.child_targets[i];
                    let column = Expression::column_ref("", child_type.clone(), plan_columns[i], 0);
                    let right = add_cast_to_type(&context, column, compare_type, false)?;
                    join.conditions.push(JoinCondition {
                        left: push_collation(&context, left, compare_type)?,
                        right: push_collation(&context, right, compare_type)?,
                        comparison: subquery.comparison_type,
                    });
                }
            }
            replace_root(root, |root| {
                Ok(LogicalOperator::new(LogicalKind::ComparisonJoin(Box::new(join)))
                    .with_children(vec![root, plan]))
            })?;
            Ok(Expression::column_ref(
                name,
                return_type,
                ColumnBinding::new(mark_index, 0),
                0,
            ))
        }
    }
}

/// A dependent join of `original_plan` with a right side still to be added (DuckDB's
/// `CreateDuplicateEliminatedJoin`).
fn create_duplicate_eliminated_join(
    correlated_columns: &CorrelatedColumns,
    join_type: JoinType,
    perform_delim: bool,
) -> LogicalDependentJoin {
    let mut join = LogicalDependentJoin::new(join_type);
    join.correlated_columns = correlated_columns.clone();
    join.perform_delim = perform_delim;
    join
}

/// Whether duplicate elimination can group by a column of this type (DuckDB's
/// `PerformDelimOnType`): not for lists.
fn perform_delim_on_type(ty: &LogicalType) -> bool {
    if ty.physical_type() == PhysicalType::List {
        return false;
    }
    if ty.physical_type() == PhysicalType::Struct
        && let Some(children) = ty.struct_children()
    {
        return children.iter().all(|(_, child)| perform_delim_on_type(child));
    }
    true
}

/// Like `is_volatile`, but `error()` does not count: it is deterministic, so it can be
/// evaluated once per distinct correlated value (DuckDB 2.0.1's `IsVolatileIgnoringError`).
/// Casts, comparisons and `BETWEEN` are functions in 2.0.1 and are treated as such.
fn is_volatile_ignoring_error(expression: &Expression) -> bool {
    match &expression.kind {
        ExpressionKind::Function(function) => {
            if function.lambda.is_some()
                || (function.function.name != "error"
                    && function.function.stability == roastedduck_function::Stability::Volatile)
            {
                return expression.is_volatile();
            }
        }
        ExpressionKind::Between(_)
        | ExpressionKind::Case(_)
        | ExpressionKind::Cast(_)
        | ExpressionKind::Comparison(_)
        | ExpressionKind::Conjunction(_)
        | ExpressionKind::Operator(_) => {}
        _ => return expression.is_volatile(),
    }
    roastedduck_common::stack::grow(|| expression.children().into_iter().any(is_volatile_ignoring_error))
}

/// DuckDB 2.0.1's `HasVolatileExpressionsIgnoringError`.
fn has_volatile_expressions_ignoring_error(op: &LogicalOperator) -> bool {
    let mut is_volatile = false;
    op.for_each_expression(|expression| is_volatile = is_volatile || is_volatile_ignoring_error(expression));
    is_volatile
        || roastedduck_common::stack::grow(|| op.children.iter().any(has_volatile_expressions_ignoring_error))
}

/// DuckDB 2.0.1's `PerformDuplicateElimination`: when a correlated column cannot be
/// grouped, or the dependent side is volatile, a `delim_index` row number column is added
/// and used instead.
fn perform_duplicate_elimination(
    binder: &Binder,
    correlated_columns: &mut CorrelatedColumns,
    dependent_plan: Option<&LogicalOperator>,
) -> bool {
    let mut perform_delim = dependent_plan.is_none_or(|plan| !has_volatile_expressions_ignoring_error(plan));
    if perform_delim && !binder.context.config.enable_optimizer {
        // Without optimizations duplicate elimination always happens.
        return true;
    }
    if perform_delim
        && !correlated_columns
            .iter()
            .all(|column| perform_delim_on_type(&column.logical_type))
    {
        perform_delim = false;
    }
    if perform_delim {
        return true;
    }
    correlated_columns.add_column(CorrelatedColumnInfo {
        binding: ColumnBinding::new(binder.generate_table_index(), 0),
        logical_type: LogicalType::BIGINT,
        name: "delim_index".into(),
        depth: 0,
    });
    correlated_columns.set_delim_index_to_zero();
    false
}

/// DuckDB's `PlanCorrelatedSubquery`: a dependent join of `root` with the subquery.
fn plan_correlated_subquery(
    binder: &Binder,
    subquery: &mut BoundSubqueryExpression,
    name: roastedduck_common::ByteString,
    return_type: LogicalType,
    root: &mut LogicalOperator,
    mut plan: LogicalOperator,
) -> Result<Expression> {
    let context = binder.context.clone();
    let subquery_type = subquery.subquery_type;
    // Deterministic ANY subqueries keep duplicate elimination. Volatile ones need row
    // identity like other correlated subqueries: sharing one result between equal outer
    // values changes their evaluation cardinality.
    let perform_delim =
        if subquery_type == SubqueryType::Any && !has_volatile_expressions_ignoring_error(&plan) {
            true
        } else {
            perform_duplicate_elimination(binder, &mut subquery.binder.correlated_columns, Some(&plan))
        };
    let correlated_columns = subquery.binder.correlated_columns.clone();
    match subquery_type {
        SubqueryType::Scalar => {
            // A SINGLE join on the correlated columns only (NULLs compare equal).
            let plan_column = *plan
                .column_bindings()
                .last()
                .ok_or_else(|| Error::internal("scalar subquery without columns"))?;
            replace_root(root, |root| {
                let join =
                    create_duplicate_eliminated_join(&correlated_columns, JoinType::Single, perform_delim);
                Ok(LogicalOperator::new(LogicalKind::DependentJoin(Box::new(join)))
                    .with_children(vec![root, plan]))
            })?;
            Ok(Expression::column_ref(name, return_type, plan_column, 0))
        }
        SubqueryType::Exists => {
            let mark_index = binder.generate_table_index();
            replace_root(root, |root| {
                let mut join =
                    create_duplicate_eliminated_join(&correlated_columns, JoinType::Mark, perform_delim);
                join.join.mark_index = mark_index;
                join.any_join = true;
                Ok(LogicalOperator::new(LogicalKind::DependentJoin(Box::new(join)))
                    .with_children(vec![root, plan]))
            })?;
            Ok(Expression::column_ref(
                name,
                return_type,
                ColumnBinding::new(mark_index, 0),
                0,
            ))
        }
        _ => {
            if is_extremum_rewrite_valid(subquery) {
                // Planned like a scalar subquery: one aggregated row per right side.
                let result = plan_extremum_rewrite(binder, subquery, &mut plan)?;
                replace_root(root, |root| {
                    let join = create_duplicate_eliminated_join(
                        &correlated_columns,
                        JoinType::Single,
                        perform_delim,
                    );
                    Ok(LogicalOperator::new(LogicalKind::DependentJoin(Box::new(join)))
                        .with_children(vec![root, plan]))
                })?;
                return Ok(result);
            }
            // A correlated MARK join: NULLs compare equal only on the correlated columns.
            let mark_index = binder.generate_table_index();
            if is_multi_column_comparison(subquery) {
                // The hash join's mark handling is hard-coded for one comparison.
                return Err(Error::not_implemented(
                    "Correlated IN/ANY/ALL with multiple columns not yet supported",
                ));
            }
            let plan_columns = plan.column_bindings();
            let left = std::mem::take(&mut subquery.children)
                .into_iter()
                .next()
                .ok_or_else(|| Error::internal("ANY without a child"))?;
            let child_type = subquery.child_types[0].clone();
            let compare_type = subquery.child_targets[0].clone();
            let right = add_cast_to_type(
                &context,
                Expression::column_ref("", child_type, plan_columns[0], 0),
                &compare_type,
                false,
            )?;
            let left = push_collation(&context, left, &compare_type)?;
            let right = push_collation(&context, right, &compare_type)?;
            let condition = Expression::comparison(subquery.comparison_type, left, right);
            replace_root(root, |root| {
                let mut join =
                    create_duplicate_eliminated_join(&correlated_columns, JoinType::Mark, perform_delim);
                join.join.mark_index = mark_index;
                join.any_join = true;
                join.condition = Some(condition);
                Ok(LogicalOperator::new(LogicalKind::DependentJoin(Box::new(join)))
                    .with_children(vec![root, plan]))
            })?;
            Ok(Expression::column_ref(
                name,
                return_type,
                ColumnBinding::new(mark_index, 0),
                0,
            ))
        }
    }
}

/// Plans one subquery below `root` (DuckDB's `Binder::PlanSubquery`). Flattening a
/// correlated subquery recurses along its plan, whose depth binding decided: the stack grows
/// here when it runs low ([`roastedduck_common::stack::grow`]).
pub(crate) fn plan_subquery(
    binder: &mut Binder,
    expression: Expression,
    root: &mut LogicalOperator,
) -> Result<Expression> {
    roastedduck_common::stack::grow(|| plan_subquery_here(binder, expression, root))
}

fn plan_subquery_here(
    binder: &mut Binder,
    expression: Expression,
    root: &mut LogicalOperator,
) -> Result<Expression> {
    let name = expression.name();
    let return_type = expression.return_type.clone();
    let ExpressionKind::Subquery(mut subquery) = expression.kind else {
        return Err(Error::internal("expected a subquery"));
    };
    let plan = std::mem::replace(
        &mut subquery.subquery.plan,
        LogicalOperator::new(LogicalKind::DummyScan { table_index: 0 }),
    );
    let result = if subquery.is_correlated() {
        plan_correlated_subquery(binder, &mut subquery, name, return_type, root, plan)?
    } else {
        plan_uncorrelated_subquery(binder, &mut subquery, name, return_type, root, plan)?
    };
    binder.increase_depth()?;
    Ok(result)
}

/// Plans the subqueries in `expression` as joins below `root` and replaces them with
/// references to the join's output, children first (DuckDB's `Binder::PlanSubqueries`).
pub(crate) fn plan_subqueries_with(
    binder: &mut Binder,
    expression: &mut Expression,
    root: &mut LogicalOperator,
) -> Result<()> {
    if !expression.has_subquery() {
        return Ok(());
    }
    roastedduck_common::stack::grow(|| {
        expression.try_for_each_child_mut(|child| plan_subqueries_with(binder, child, root))
    })?;
    if matches!(expression.kind, ExpressionKind::Subquery(_)) {
        let placeholder = Expression::constant(Value::null(LogicalType::SQLNULL));
        let subquery = std::mem::replace(expression, placeholder);
        *expression = plan_subquery(binder, subquery, root)?;
    }
    Ok(())
}

/// [`plan_subqueries_with`] with the scope's binder.
pub fn plan_subqueries(
    scope: &mut BindScope<'_>,
    expression: &mut Expression,
    root: &mut LogicalOperator,
) -> Result<()> {
    plan_subqueries_with(scope.binder, expression, root)
}

/// A LATERAL join: a dependent join of `left` and `right` (DuckDB 2.0.1's
/// `Binder::PlanLateralJoin`). Its condition is split into join conditions when the
/// dependent join is flattened.
pub(crate) fn plan_lateral_join_with(
    binder: &Binder,
    left: LogicalOperator,
    right: LogicalOperator,
    correlated: &mut CorrelatedColumns,
    join_type: JoinType,
    condition: Option<Expression>,
) -> Result<LogicalOperator> {
    if let Some(condition) = &condition
        && condition.has_subquery()
    {
        return Err(
            Error::binder("Subqueries are not supported in LATERAL join conditions")
                .with_location(condition.location()),
        );
    }
    let perform_delim = perform_duplicate_elimination(binder, correlated, Some(&right));
    let mut join = create_duplicate_eliminated_join(correlated, join_type, perform_delim);
    join.any_join = false;
    join.propagate_null_values = join_type != JoinType::Inner;
    join.condition = condition;
    Ok(LogicalOperator::new(LogicalKind::DependentJoin(Box::new(join))).with_children(vec![left, right]))
}

/// [`plan_lateral_join_with`] with the scope's binder.
pub fn plan_lateral_join(
    scope: &mut BindScope<'_>,
    left: LogicalOperator,
    right: LogicalOperator,
    correlated: &mut CorrelatedColumns,
    join_type: JoinType,
    condition: Option<Expression>,
) -> Result<LogicalOperator> {
    plan_lateral_join_with(scope.binder, left, right, correlated, join_type, condition)
}

/// Whether an operator's join conditions are planned per join side (DuckDB's
/// `HasJoinConditionExpressions`).
fn has_join_condition_expressions(op: &LogicalOperator) -> bool {
    matches!(
        op.operator_type(),
        LogicalOperatorType::LogicalAsofJoin
            | LogicalOperatorType::LogicalComparisonJoin
            | LogicalOperatorType::LogicalAnyJoin
    )
}

/// Takes over the columns binding added to each scan of `op`, those of the plans of its
/// subqueries included ([`crate::operator::LogicalGet::sync_column_ids`]).
fn sync_scan_column_ids(op: &mut LogicalOperator) {
    if let LogicalKind::Get(get) = &mut op.kind {
        get.sync_column_ids();
    }
    op.for_each_expression_mut(sync_subquery_scans);
    roastedduck_common::stack::grow(|| {
        for child in &mut op.children {
            sync_scan_column_ids(child);
        }
    });
}

fn sync_subquery_scans(expression: &mut Expression) {
    if let ExpressionKind::Subquery(subquery) = &mut expression.kind {
        sync_scan_column_ids(&mut subquery.subquery.plan);
    }
    roastedduck_common::stack::grow(|| expression.for_each_child_mut(sync_subquery_scans));
}

/// Recursively plans the subqueries binding left in a plan and its join conditions, from
/// the outermost to the innermost (DuckDB 2.0.1's `RecursiveDependentJoinPlanner`).
#[derive(Debug)]
pub struct RecursiveDependentJoinPlanner<'a> {
    binder: &'a mut Binder,
}

impl RecursiveDependentJoinPlanner<'_> {
    /// DuckDB's `RecursiveDependentJoinPlanner::Plan`.
    pub fn plan(binder: &mut Binder, op: &mut LogicalOperator) -> Result<()> {
        // The statement is bound: every scan outputs the columns binding added to it (a
        // MERGE's row id is added after its join is bound), as DuckDB's `AddColumnId`
        // changes the scan itself, so the rewrites below see the final output bindings.
        sync_scan_column_ids(op);
        let mut planner = RecursiveDependentJoinPlanner { binder };
        planner.plan_operator(op)?;
        Ok(())
    }

    /// Plans the subqueries of `op`'s expressions on top of `root` (DuckDB's
    /// `VisitOperatorExpressions` with `VisitReplace(BoundSubqueryExpression &)`): an
    /// expression is checked before its children, and a planned subquery's children are
    /// not visited.
    fn visit_expression(&mut self, expression: &mut Expression, root: &mut LogicalOperator) -> Result<()> {
        if matches!(expression.kind, ExpressionKind::Subquery(_)) {
            let placeholder = Expression::constant(Value::null(LogicalType::SQLNULL));
            let subquery = std::mem::replace(expression, placeholder);
            *expression = plan_subquery(self.binder, subquery, root)?;
            return Ok(());
        }
        if !expression.has_subquery() {
            return Ok(());
        }
        roastedduck_common::stack::grow(|| {
            expression.try_for_each_child_mut(|child| self.visit_expression(child, root))
        })
    }

    /// DuckDB's `PlanJoinSubqueries`: each subquery of a join condition is planned on the
    /// side it references, children first.
    fn plan_join_subqueries(
        &mut self,
        children: &mut [LogicalOperator],
        expression: &mut Expression,
        uncorrelated_side: JoinSide,
    ) -> Result<()> {
        if !expression.has_subquery() {
            return Ok(());
        }
        roastedduck_common::stack::grow(|| {
            expression
                .try_for_each_child_mut(|child| self.plan_join_subqueries(children, child, uncorrelated_side))
        })?;
        if !matches!(expression.kind, ExpressionKind::Subquery(_)) {
            return Ok(());
        }
        let left = table_references(&children[0]);
        let right = table_references(&children[1]);
        let mut side = JoinSide::current(expression, &left, &right);
        if side == JoinSide::None {
            side = uncorrelated_side;
        }
        let root = match side {
            JoinSide::Left => &mut children[0],
            JoinSide::Right => &mut children[1],
            _ => {
                return Err(Error::not_implemented(
                    "Correlated subquery in a non-inner join condition cannot reference both sides of the join",
                ));
            }
        };
        let placeholder = Expression::constant(Value::null(LogicalType::SQLNULL));
        let subquery = std::mem::replace(expression, placeholder);
        *expression = plan_subquery(self.binder, subquery, root)?;
        Ok(())
    }

    /// DuckDB's `PlanJoinExpressions`.
    fn plan_join_expressions(&mut self, op: &mut LogicalOperator) -> Result<()> {
        let LogicalOperator { kind, children, .. } = op;
        if children.len() != 2 {
            return Err(Error::internal("join without two inputs"));
        }
        match kind {
            LogicalKind::ComparisonJoin(join) => {
                for condition in &mut join.conditions {
                    self.plan_join_subqueries(children, &mut condition.left, JoinSide::Left)?;
                    self.plan_join_subqueries(children, &mut condition.right, JoinSide::Right)?;
                }
                // 2.0.1 keeps the other predicates as non-comparison join conditions.
                if let Some(predicate) = &mut join.predicate {
                    self.plan_join_subqueries(children, predicate, JoinSide::Left)?;
                }
            }
            LogicalKind::AnyJoin { condition, .. } => {
                self.plan_join_subqueries(children, condition, JoinSide::Left)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// DuckDB's `PlanJoinChildFilters`: subqueries in the filters directly below a join.
    fn plan_join_child_filters(&mut self, op: &mut LogicalOperator) -> Result<()> {
        if !has_join_condition_expressions(op) {
            return Ok(());
        }
        for child in &mut op.children {
            if !matches!(child.kind, LogicalKind::Filter { .. }) {
                continue;
            }
            let LogicalOperator {
                expressions,
                children,
                ..
            } = child;
            let input = children
                .first_mut()
                .ok_or_else(|| Error::internal("filter without input"))?;
            for expression in expressions {
                plan_subqueries_with(self.binder, expression, input)?;
            }
        }
        Ok(())
    }

    /// DuckDB's `PlanOperator`.
    fn plan_operator(&mut self, op: &mut LogicalOperator) -> Result<BindingReplacementGraph> {
        roastedduck_common::stack::grow(|| self.plan_operator_here(op))
    }

    fn plan_operator_here(&mut self, op: &mut LogicalOperator) -> Result<BindingReplacementGraph> {
        self.plan_join_child_filters(op)?;
        if let LogicalKind::AnyJoin { condition, .. } = &op.kind
            && condition.has_subquery()
        {
            return self.plan_any_join_condition(op);
        }
        let old_output = op.column_bindings();
        let mut replacements = BindingReplacementGraph::default();
        if !op.children.is_empty() {
            // Collect the CTEs on the way down.
            if let LogicalKind::RecursiveCte {
                table_index,
                correlated_columns,
                ..
            }
            | LogicalKind::MaterializedCte {
                table_index,
                correlated_columns,
                ..
            } = &op.kind
            {
                self.binder
                    .register_recursive_cte(*table_index, correlated_columns.clone());
            }
            if has_join_condition_expressions(op) {
                self.plan_join_expressions(op)?;
            } else {
                for i in 0..op.children.len() {
                    let mut root = std::mem::replace(
                        &mut op.children[i],
                        LogicalOperator::new(LogicalKind::DummyScan { table_index: 0 }),
                    );
                    let planned = op.try_for_each_expression_mut(|expression| {
                        self.visit_expression(expression, &mut root)
                    });
                    op.children[i] = root;
                    planned?;
                }
            }
            for i in 0..op.children.len() {
                ColumnBindingRewrite::rewrite_child(op, i, None, |child, child_replacements| {
                    *child_replacements = self.plan_operator(child)?;
                    replacements.merge(child_replacements)
                })?;
            }
        }
        ColumnBindingRewrite::validate_output(&old_output, &op.column_bindings(), &replacements)?;
        Ok(replacements)
    }

    /// DuckDB's `PlanAnyJoinCondition`.
    fn plan_any_join_condition(&mut self, op: &mut LogicalOperator) -> Result<BindingReplacementGraph> {
        let old_output = op.column_bindings();
        let mut replacements = BindingReplacementGraph::default();
        for i in 0..op.children.len() {
            ColumnBindingRewrite::rewrite_child(op, i, None, |child, child_replacements| {
                *child_replacements = self.plan_operator(child)?;
                replacements.merge(child_replacements)
            })?;
        }
        let mut pair_replacements = BindingReplacementGraph::default();
        if crate::subquery::try_rewrite_pair_dependent_join_condition(
            self.binder,
            op,
            &mut pair_replacements,
        )? {
            replacements.merge(&pair_replacements)?;
            let recursive = self.plan_operator(op)?;
            replacements.merge(&recursive)?;
            ColumnBindingRewrite::validate_output(&old_output, &op.column_bindings(), &replacements)?;
            return Ok(replacements);
        }
        {
            let LogicalOperator { kind, children, .. } = op;
            let LogicalKind::AnyJoin { condition, .. } = kind else {
                return Err(Error::internal("expected an ANY join"));
            };
            self.plan_join_subqueries(children, condition, JoinSide::Left)?;
        }
        for i in 0..op.children.len() {
            ColumnBindingRewrite::rewrite_child(op, i, None, |child, child_replacements| {
                *child_replacements = self.plan_operator(child)?;
                replacements.merge(child_replacements)
            })?;
        }
        ColumnBindingRewrite::validate_output(&old_output, &op.column_bindings(), &replacements)?;
        Ok(replacements)
    }
}
