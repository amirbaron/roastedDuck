//! DISTINCT, ORDER BY and LIMIT of query nodes (DuckDB's `PrepareModifiers`,
//! `BindModifiers`, `BindLimitValue` and `VisitQueryNode`).

use roastedduck_ast::{ExpressionType, ParsedExpression, ParsedExpressionKind, ResultModifier};
use roastedduck_common::{Error, Result};
use roastedduck_function::cast::{CastParameters, ValueCast};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

use super::BoundResultModifier;
use crate::ColumnBinding;
use crate::binder::expression::{expand_star_expression, push_collation};
use crate::binder::{BindScope, Binder};
use crate::context::ClientContext;
use crate::expression::{BoundOrderByNode, BoundOrderModifier, Expression, ExpressionKind};
use crate::expression_binder::{
    BaseBinder, ExpressionBinder, OrderBinder, SelectBindState, parsed_has_parameter,
};
use crate::generated::enums::DistinctType;
use crate::operator::{BoundLimitNode, LogicalKind, LogicalOperator};

/// The largest LIMIT or OFFSET found while a query runs (`PhysicalLimit::MAX_LIMIT_VALUE`).
const MAX_LIMIT_VALUE: i64 = 1 << 62;

/// Where ORDER BY terms are matched: the node's own select list (SELECT), or the select
/// lists of the operands' binders (set operations, which cannot add columns).
pub enum OrderTargets<'a> {
    SelectList(&'a mut Vec<ParsedExpression>),
    SetOperation(&'a [Binder]),
}

/// Binds one ORDER BY / DISTINCT ON term (DuckDB's `BindOrderExpression`).
fn bind_order_expression(
    scope: &BindScope<'_>,
    targets: &mut OrderTargets<'_>,
    bind_state: &mut SelectBindState,
    component: &str,
    expr: ParsedExpression,
) -> Result<Option<Expression>> {
    let mut order_binder = match targets {
        OrderTargets::SelectList(list) => {
            OrderBinder::new(vec![&*scope.binder], Some(&mut **list), bind_state, component)
        }
        OrderTargets::SetOperation(binders) => {
            OrderBinder::new(binders.iter().collect(), None, bind_state, component)
        }
    };
    order_binder.bind(expr)
}

/// Expands stars in a modifier term against the operand that defines the columns.
fn expand_order_star(
    scope: &mut BindScope<'_>,
    targets: &OrderTargets<'_>,
    expr: ParsedExpression,
) -> Result<Vec<ParsedExpression>> {
    let mut list = Vec::new();
    match targets {
        OrderTargets::SelectList(_) => expand_star_expression(scope, expr, &mut list)?,
        OrderTargets::SetOperation(binders) => {
            let Some(first) = binders.first() else {
                return Err(Error::internal("set operation without operands"));
            };
            let mut binder = first.clone();
            let mut operand_scope = BindScope::root(&mut binder);
            expand_star_expression(&mut operand_scope, expr, &mut list)?;
        }
    }
    Ok(list)
}

/// DuckDB's `Binder::PrepareModifiers`: binds DISTINCT ON / ORDER BY to select-list
/// positions and LIMIT/OFFSET values; the result types come later in [`bind_modifiers`].
pub fn prepare_modifiers(
    scope: &mut BindScope<'_>,
    modifiers: &mut Vec<ResultModifier>,
    mut targets: OrderTargets<'_>,
    bind_state: &mut SelectBindState,
    column_count: usize,
    bound: &mut Vec<BoundResultModifier>,
) -> Result<()> {
    for modifier in modifiers.drain(..) {
        match modifier {
            ResultModifier::Distinct(mut distinct) => {
                let distinct_type = if distinct.distinct_on_targets.is_empty() {
                    DistinctType::Distinct
                } else {
                    DistinctType::DistinctOn
                };
                if distinct.distinct_on_targets.is_empty() {
                    for i in 0..column_count {
                        distinct
                            .distinct_on_targets
                            .push(ParsedExpression::constant(Value::integer(1 + i as i32)));
                    }
                }
                let mut targets_bound: Vec<Expression> = Vec::new();
                for target in distinct.distinct_on_targets {
                    for expr in expand_order_star(scope, &targets, target)? {
                        let Some(expr) =
                            bind_order_expression(scope, &mut targets, bind_state, "DISTINCT ON", expr)?
                        else {
                            continue;
                        };
                        if !targets_bound.iter().any(|existing| existing.equals(&expr)) {
                            targets_bound.push(expr);
                        }
                    }
                }
                bound.push(BoundResultModifier::Distinct {
                    distinct_type,
                    targets: targets_bound,
                });
            }
            ResultModifier::Order(order) => {
                let config = scope.context.config.clone();
                if let [single] = order.orders.as_slice()
                    && let ParsedExpressionKind::Star(star) = &single.expression.kind
                    && star.exclude_list.is_empty()
                    && star.replace_list.is_empty()
                    && star.expr.is_none()
                {
                    // ORDER BY ALL
                    let order_type = config.resolve_order(single.order_type);
                    let null_order = config.resolve_null_order(order_type, single.null_order);
                    bound.push(BoundResultModifier::Order(BoundOrderModifier {
                        orders: vec![BoundOrderByNode::new(
                            order_type,
                            null_order,
                            Expression::constant(Value::varchar("ALL")),
                        )],
                    }));
                    continue;
                }
                let mut order = order;
                // `debug_order_verification = 'create_sort_key'`: ORDER BY x, y becomes ORDER BY
                // create_sort_key(x, 'ASCENDING NULLS_LAST', y, ...), when the order can name
                // expressions outside the select list and no key is a literal.
                if config.order_verification == crate::context::OrderVerification::CreateSortKey
                    && matches!(targets, OrderTargets::SelectList(_))
                    && !order
                        .orders
                        .iter()
                        .any(|node| node.expression.expression_type == roastedduck_ast::ExpressionType::ValueConstant)
                {
                    let mut parameters = Vec::with_capacity(order.orders.len() * 2);
                    for node in std::mem::take(&mut order.orders) {
                        let order_type = config.resolve_order(node.order_type);
                        let null_order = config.resolve_null_order(order_type, node.null_order);
                        parameters.push(*node.expression);
                        parameters.push(ParsedExpression::string_constant(format!(
                            "{} {}",
                            order_type.name(),
                            null_order.name()
                        )));
                    }
                    order.orders.push(roastedduck_ast::OrderByNode {
                        order_type: roastedduck_ast::OrderType::Ascending,
                        null_order: roastedduck_ast::OrderByNullType::NullsLast,
                        expression: Box::new(ParsedExpression::function("create_sort_key", parameters)),
                    });
                }
                let mut orders = Vec::new();
                for node in order.orders {
                    let order_type = config.resolve_order(node.order_type);
                    let null_order = config.resolve_null_order(order_type, node.null_order);
                    for expr in expand_order_star(scope, &targets, *node.expression)? {
                        if let Some(expr) =
                            bind_order_expression(scope, &mut targets, bind_state, "ORDER BY", expr)?
                        {
                            orders.push(BoundOrderByNode::new(order_type, null_order, expr));
                        }
                    }
                }
                if !orders.is_empty() {
                    bound.push(BoundResultModifier::Order(BoundOrderModifier { orders }));
                }
            }
            ResultModifier::Limit(limit) => {
                let is_percentage = limit.limit_type == roastedduck_ast::LimitValueType::Percentage;
                let limit_node = match limit.limit {
                    Some(value) => {
                        bind_limit_value(scope, &mut targets, bind_state, *value, is_percentage, false)?
                    }
                    None => BoundLimitNode::Unset,
                };
                let offset_node = match limit.offset {
                    Some(value) => bind_limit_value(scope, &mut targets, bind_state, *value, false, true)?,
                    None => BoundLimitNode::Unset,
                };
                bound.push(BoundResultModifier::Limit {
                    limit: limit_node,
                    offset: offset_node,
                });
            }
        }
    }
    Ok(())
}

/// DuckDB's `Binder::BindLimitValue`.
fn bind_limit_value(
    scope: &mut BindScope<'_>,
    targets: &mut OrderTargets<'_>,
    bind_state: &mut SelectBindState,
    mut value: ParsedExpression,
    is_percentage: bool,
    is_offset: bool,
) -> Result<BoundLimitNode> {
    let target_type = if is_percentage {
        LogicalType::DOUBLE
    } else {
        LogicalType::BIGINT
    };
    let original = value.clone();
    let mut new_binder = scope.binder.child()?;
    let expr = {
        let mut child_scope = BindScope {
            binder: &mut new_binder,
            outer: Some(scope),
        };
        let mut binder = {
            let (inner, outer) = child_scope.split();
            BaseBinder::new(inner, outer)
        };
        binder.state().target_type = Some(target_type.clone());
        binder.bind(&mut value, true)?
    };
    if expr.has_subquery() {
        let OrderTargets::SelectList(_) = targets else {
            return Err(Error::binder(
                "Subquery in LIMIT/OFFSET not supported in set operation",
            ));
        };
        let mut order_binder = match targets {
            OrderTargets::SelectList(list) => {
                OrderBinder::new(vec![&*scope.binder], Some(&mut **list), bind_state, "LIMIT")
            }
            OrderTargets::SetOperation(_) => return Err(Error::internal("set operation limit")),
        };
        let reference = order_binder.create_extra_reference(original)?;
        return Ok(if is_percentage {
            BoundLimitNode::ExpressionPercentage(Box::new(reference))
        } else {
            BoundLimitNode::ExpressionValue(Box::new(reference))
        });
    }
    // A failed constant expression only raises once a row reaches the
    // LIMIT operator. Empty inputs never evaluate that expression.
    if expr.is_foldable()
        && let Ok(value) = scope.context.evaluator.evaluate_scalar(&expr)
    {
        let value = value.cast_with(&scope.context.casts, &target_type, &mut CastParameters::new())?;
        if is_percentage {
            let percentage = if value.is_null() {
                100.0
            } else {
                value.as_f64().unwrap_or_default()
            };
            if percentage.is_nan() || !(0.0..=100.0).contains(&percentage) {
                return Err(Error::out_of_range(
                    "Limit percent out of range, should be between 0% and 100%",
                ));
            }
            return Ok(BoundLimitNode::ConstantPercentage(percentage));
        }
        let constant = if value.is_null() {
            if is_offset { 0 } else { i64::MAX }
        } else {
            value.as_i128().unwrap_or_default() as i64
        };
        if constant < 0 {
            return Err(Error::binder("LIMIT/OFFSET cannot be negative").with_location(expr.location()));
        }
        // In a plan DuckDB prepared earlier a parameter is an expression, whose value is checked
        // when the first row reaches the LIMIT operator.
        if constant > MAX_LIMIT_VALUE
            && !value.is_null()
            && scope
                .binder
                .with_parameters(|parameters| parameters.reuses_plan)
                .unwrap_or(false)
            && parsed_has_parameter(&mut original.clone())
        {
            return Ok(BoundLimitNode::ExpressionValue(Box::new(expr)));
        }
        return Ok(BoundLimitNode::ConstantValue(constant as u64));
    }
    if !new_binder.correlated_columns.is_empty() {
        return Err(Error::binder("Correlated columns not supported in LIMIT/OFFSET"));
    }
    scope.binder.move_correlated_expressions(&mut new_binder);
    Ok(if is_percentage {
        BoundLimitNode::ExpressionPercentage(Box::new(expr))
    } else {
        BoundLimitNode::ExpressionValue(Box::new(expr))
    })
}

/// A reference to result column `index` (DuckDB's `CreateOrderExpression`).
fn create_order_expression(
    expr: &Expression,
    names: &[roastedduck_common::ByteString],
    types: &[LogicalType],
    table_index: u64,
    index: usize,
) -> Result<Expression> {
    let Some(ty) = types.get(index) else {
        return Err(Error::binder(format!(
            "ORDER term out of range - should be between 1 and {}",
            types.len()
        ))
        .with_location(expr.location()));
    };
    // A selected column has its output name. Only extra sort columns
    // need the original expression's alias.
    let alias = names.get(index).unwrap_or(&expr.alias).clone();
    Ok(Expression::column_ref(
        alias,
        ty.clone(),
        ColumnBinding::new(table_index, index as u64),
        0,
    ))
}

/// Turns a position constant into a column reference (DuckDB's
/// `FinalizeBindOrderExpression`); `None` for ORDER BY ALL.
fn finalize_order_expression(
    expr: &Expression,
    table_index: u64,
    names: &[roastedduck_common::ByteString],
    types: &[LogicalType],
    bind_state: &SelectBindState,
) -> Result<Option<Expression>> {
    let Some(value) = expr.as_constant() else {
        return Err(Error::internal("Unknown type in FinalizeBindOrderExpression"));
    };
    match value.logical_type().id() {
        LogicalTypeId::UBigInt => {
            let index = value.as_i128().unwrap_or_default() as usize;
            create_order_expression(expr, names, types, table_index, bind_state.final_index(index)).map(Some)
        }
        LogicalTypeId::Varchar => Ok(None),
        LogicalTypeId::Struct => {
            let children = value.children().unwrap_or_default();
            let index = children.first().and_then(Value::as_i128).unwrap_or_default() as usize;
            let mut result = create_order_expression(expr, names, types, table_index, index)?;
            if let Some(collation) = children.get(1) {
                let collation = collation.to_varchar_bytes()?;
                if !collation.is_empty() {
                    if types[index].id() != LogicalTypeId::Varchar {
                        return Err(Error::binder("COLLATE can only be applied to varchar columns")
                            .with_location(result.location()));
                    }
                    result.return_type = LogicalType::with_info(
                        LogicalTypeId::Varchar,
                        roastedduck_types::TypeInfo::String(roastedduck_types::StringTypeInfo { collation }),
                    );
                }
            }
            Ok(Some(result))
        }
        _ => Err(Error::internal("Unknown type in FinalizeBindOrderExpression")),
    }
}

/// Gives modifier terms their result types (DuckDB's `Binder::BindModifiers`).
pub fn bind_modifiers(
    context: &ClientContext,
    modifiers: &mut [BoundResultModifier],
    table_index: u64,
    names: &[roastedduck_common::ByteString],
    types: &[LogicalType],
    bind_state: &SelectBindState,
) -> Result<()> {
    for modifier in modifiers {
        match modifier {
            BoundResultModifier::Distinct { targets, .. } => {
                let mut finalized = Vec::with_capacity(targets.len());
                for target in targets.drain(..) {
                    let target = finalize_order_expression(&target, table_index, names, types, bind_state)?
                        .ok_or_else(|| Error::internal("DISTINCT ON ORDER BY ALL not supported"))?;
                    let ty = target.return_type.clone();
                    finalized.push(push_collation(context, target, &ty)?);
                }
                *targets = finalized;
            }
            BoundResultModifier::Limit { limit, offset } => {
                for node in [limit, offset] {
                    if let Some(expr) = node.expression_mut() {
                        if expr.expression_type == ExpressionType::ValueConstant
                            && let Some(finalized) =
                                finalize_order_expression(expr, table_index, names, types, bind_state)?
                        {
                            *expr = finalized;
                        }
                        if let ExpressionKind::ColumnRef(column) = &expr.kind
                            && let Some(ty) = types.get(column.binding.column_index as usize)
                        {
                            expr.return_type = ty.clone();
                        }
                    }
                }
            }
            BoundResultModifier::Order(order) => {
                let mut order_by_all = false;
                let mut finalized = Vec::with_capacity(order.orders.len());
                for node in order.orders.drain(..) {
                    if let Some(expression) =
                        finalize_order_expression(&node.expression, table_index, names, types, bind_state)?
                    {
                        finalized.push(BoundOrderByNode { expression, ..node });
                    } else {
                        order_by_all = true;
                        finalized.push(BoundOrderByNode {
                            expression: Expression::constant(Value::null(LogicalType::SQLNULL)),
                            ..node
                        });
                    }
                }
                if order_by_all {
                    let (order_type, null_order) = (finalized[0].order_type, finalized[0].null_order);
                    finalized = types
                        .iter()
                        .enumerate()
                        .map(|(i, ty)| {
                            let alias = names.get(i).cloned().unwrap_or_default();
                            BoundOrderByNode::new(
                                order_type,
                                null_order,
                                Expression::column_ref(
                                    alias,
                                    ty.clone(),
                                    ColumnBinding::new(table_index, i as u64),
                                    0,
                                ),
                            )
                        })
                        .collect();
                }
                for node in &mut finalized {
                    let mut expression =
                        std::mem::replace(&mut node.expression, Expression::constant(Value::default()));
                    // `debug_order_verification = 'variant'`: order through the VARIANT
                    // comparator, the cast on the bound expression.
                    if context.config.order_verification == crate::context::OrderVerification::Variant
                        && expression.return_type.id() != roastedduck_types::LogicalTypeId::Variant
                    {
                        expression = crate::function_binder::add_cast_to_type(
                            context,
                            expression,
                            &roastedduck_types::LogicalType::variant(),
                            false,
                        )?;
                    }
                    let ty = expression.return_type.clone();
                    node.expression = push_collation(context, expression, &ty)?;
                }
                order.orders = finalized;
            }
        }
    }
    Ok(())
}

/// Plans the modifiers on top of `root` (DuckDB's `Binder::VisitQueryNode`).
pub fn visit_query_node(modifiers: Vec<BoundResultModifier>, mut root: LogicalOperator) -> LogicalOperator {
    for modifier in modifiers {
        match modifier {
            BoundResultModifier::Distinct {
                distinct_type,
                targets,
            } => {
                if targets.is_empty() {
                    continue;
                }
                root = LogicalOperator::new(LogicalKind::Distinct {
                    distinct_type,
                    distinct_targets: targets,
                    order_by: None,
                })
                .with_children(vec![root]);
            }
            BoundResultModifier::Order(order) => {
                if let LogicalKind::Distinct {
                    distinct_type: DistinctType::DistinctOn,
                    order_by,
                    ..
                } = &mut root.kind
                {
                    *order_by = Some(order.clone());
                }
                root = LogicalOperator::new(LogicalKind::Order {
                    orders: order.orders,
                    projection_map: Vec::new(),
                })
                .with_children(vec![root]);
            }
            BoundResultModifier::Limit { limit, offset } => {
                root = LogicalOperator::new(LogicalKind::Limit {
                    limit,
                    offset,
                    unpruned_offset: None,
                }).with_children(vec![root]);
            }
        }
    }
    root
}
