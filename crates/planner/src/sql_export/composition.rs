//! Compose SQL scopes only when substitution preserves evaluation counts,
//! errors and the cardinality of the original operators.

use std::collections::{HashMap, HashSet};

use roastedduck_ast::visit::{VisitorMut, walk_expression};
use roastedduck_ast::{
    AggregateHandling, ExpressionType, ParsedExpression, ParsedExpressionKind, QueryNodeKind, SelectNode,
    TableRefKind,
};

use super::{BindingContext, ExportContext, ExportedChild, ExpressionExporter, field_identifier};
use crate::{ColumnBinding, Expression, ExpressionKind, LogicalKind, LogicalOperator};

/// Compression and decompression are implementation details of materialization.
pub(super) fn semantic(mut expr: &Expression) -> &Expression {
    loop {
        expr = match &expr.kind {
            ExpressionKind::Cast(cast) if cast.materialization => &cast.child,
            ExpressionKind::Function(call) if (call.function.name.as_bytes().starts_with(b"__internal_compress_")
                || call.function.name.as_bytes().starts_with(b"__internal_decompress_"))
                && !call.children.is_empty() => &call.children[0],
            _ => return expr,
        };
    }
}

fn barrier(expr: &Expression) -> bool {
    expr.any(&|e| {
        matches!(
            e.expression_type,
            ExpressionType::OperatorTry | ExpressionType::OperatorCoalesce
        ) || matches!(
            e.kind,
            ExpressionKind::Case(_)
                | ExpressionKind::Lambda(_)
                | ExpressionKind::Window(_)
                | ExpressionKind::Unnest(_)
        )
    })
}

fn eligible(mut input: &LogicalOperator) -> bool {
    while matches!(
        input.kind,
        LogicalKind::Projection { .. } | LogicalKind::Order { .. }
    ) {
        if input.expressions.iter().any(barrier) {
            return false;
        }
        input = &input.children[0];
    }
    matches!(
        input.kind,
        LogicalKind::Get(_) | LogicalKind::Filter { .. } | LogicalKind::Aggregate(_)
    )
}

fn has_aggregate(mut input: &LogicalOperator) -> bool {
    while matches!(input.kind, LogicalKind::Projection { .. }) {
        input = &input.children[0];
    }
    matches!(input.kind, LogicalKind::Aggregate(_))
}

fn effectful(expr: &Expression) -> bool {
    expr.is_volatile() || crate::expression::can_throw(expr)
}

#[derive(Clone, Copy)]
struct Properties {
    safe: bool,
    aggregate: bool,
    volatile: bool,
}

const UNKNOWN: Properties = Properties {
    safe: false,
    aggregate: false,
    volatile: true,
};

fn safe(expr: &Expression, input: &LogicalOperator) -> bool {
    let expr = semantic(expr);
    if let ExpressionKind::ColumnRef(column) = &expr.kind {
        return column.depth == 0 && properties(input, column.binding).safe;
    }
    !effectful(expr)
        && !matches!(
            expr.kind,
            ExpressionKind::Lambda(_) | ExpressionKind::Window(_) | ExpressionKind::Unnest(_)
        )
        && expr.children().iter().all(|child| safe(child, input))
}

fn properties(op: &LogicalOperator, binding: ColumnBinding) -> Properties {
    roastedduck_common::stack::grow(|| {
        let Some(i) = op.column_bindings().iter().position(|b| *b == binding) else {
            return UNKNOWN;
        };
        let (expr, aggregate) = match &op.kind {
            LogicalKind::Projection { .. } => {
                let expr = semantic(&op.expressions[i]);
                if let ExpressionKind::ColumnRef(column) = &expr.kind {
                    return properties(&op.children[0], column.binding);
                }
                (expr, false)
            }
            LogicalKind::Aggregate(agg) => {
                if let Some(group) = agg.groups.get(i) {
                    (group, false)
                } else if let Some(expr) = op.expressions.get(i - agg.groups.len()) {
                    (expr, true)
                } else {
                    return UNKNOWN;
                }
            }
            LogicalKind::Get(_) | LogicalKind::DummyScan { .. } => {
                return Properties {
                    safe: true,
                    aggregate: false,
                    volatile: false,
                };
            }
            LogicalKind::Filter { .. } | LogicalKind::Order { .. } => {
                return properties(&op.children[0], binding);
            }
            _ => return UNKNOWN,
        };
        Properties {
            safe: safe(expr, &op.children[0]),
            aggregate,
            volatile: expr.is_volatile(),
        }
    })
}

fn scope(child: &ExportedChild) -> Option<&SelectNode> {
    let query = &child.relation.query;
    let QueryNodeKind::Select(select) = &query.kind else {
        return None;
    };
    (query.cte_map.map.is_empty()
        && select.select_list.len() == child.relation.fields.len()
        && !matches!(select.from_table.kind, TableRefKind::Empty)
        && select.sample.is_none()
        && select.from_table.sample.is_none()
        && select.having.is_none()
        && select.qualify.is_none()
        && select.aggregate_handling == AggregateHandling::StandardHandling)
        .then_some(select)
}

fn leaf(expr: &ParsedExpression) -> bool {
    matches!(expr.kind, ParsedExpressionKind::ColumnRef(_))
        || matches!(&expr.kind, ParsedExpressionKind::Constant(c) if c.value().is_ok_and(|v| v.is_null()))
}

fn add_columns(expr: &Expression, uses: &mut HashMap<ColumnBinding, usize>) {
    if let ExpressionKind::ColumnRef(column) = &expr.kind {
        *uses.entry(column.binding).or_default() += 1;
    }
    for child in expr.children() {
        add_columns(child, uses);
    }
}

fn substitute(context: &mut BindingContext, child: &ExportedChild, select: &SelectNode) {
    for (field, expr) in child.relation.fields.iter().zip(&select.select_list) {
        let mut value = expr.clone();
        value.alias.clear();
        context.substitutions.insert(field.binding, value);
    }
}

/// A parent filter or aggregate can consume a safe projection exactly once.
/// Group keys are also emitted in the SELECT list and therefore count twice.
pub(super) fn compose_input(
    op: &LogicalOperator,
    child: &ExportedChild,
    context: &mut BindingContext,
) -> bool {
    let Some(source) = scope(child) else { return false };
    let input = &op.children[0];
    if !child.relation.query.modifiers.is_empty()
        || !source.group_expressions.is_empty()
        || !source.group_sets.is_empty()
        || !matches!(input.kind, LogicalKind::Projection { .. })
        || !eligible(input)
        || has_aggregate(input)
        || op.expressions.iter().any(barrier)
    {
        return false;
    }
    let mut uses = HashMap::new();
    for expr in &op.expressions {
        add_columns(expr, &mut uses);
    }
    match &op.kind {
        LogicalKind::Aggregate(agg) => {
            for group in &agg.groups {
                if barrier(group) {
                    return false;
                }
                add_columns(group, &mut uses);
                add_columns(group, &mut uses);
            }
        }
        LogicalKind::Filter { .. } => {
            if source.where_clause.is_some() {
                return false;
            }
            for binding in op.column_bindings() {
                *uses.entry(binding).or_default() += 1;
            }
        }
        _ => return false,
    }
    for (field, value) in child.relation.fields.iter().zip(&source.select_list) {
        if !leaf(value) {
            let props = properties(input, field.binding);
            if !props.safe || props.aggregate || uses.get(&field.binding).copied().unwrap_or(0) > 1 {
                return false;
            }
        }
    }
    substitute(context, child, source);
    true
}

fn size(exprs: &mut [ParsedExpression]) -> usize {
    struct Count(usize);
    impl VisitorMut for Count {
        fn visit_expression(&mut self, expr: &mut ParsedExpression) {
            self.0 += 1;
            walk_expression(self, expr);
        }
    }
    let mut count = Count(0);
    for expr in exprs {
        count.visit_expression(expr);
    }
    count.0
}

impl ExportContext<'_> {
    pub(super) fn compose_projection(
        &self,
        op: &LogicalOperator,
        child: &mut ExportedChild,
        select: &mut SelectNode,
        mut context: BindingContext,
    ) -> bool {
        let Some(source) = scope(child) else { return false };
        let input = &op.children[0];
        if select.select_list.len() == child.relation.fields.len()
            && select.select_list.iter().enumerate().all(|(i, e)| {
                matches!(&e.kind, ParsedExpressionKind::ColumnRef(c) if c.column_names == [child.alias.clone(),field_identifier(i)])
            }) {
            return true;
        }
        if !child.relation.query.modifiers.is_empty() || !eligible(input) {
            return false;
        }
        let mut uses = HashMap::new();
        let mut forwarded = HashSet::new();
        for expr in &op.expressions {
            if barrier(expr) {
                return false;
            }
            let expr = semantic(expr);
            if let ExpressionKind::ColumnRef(column) = &expr.kind {
                forwarded.insert(column.binding);
            }
            add_columns(expr, &mut uses);
        }
        let parent_effects = op.expressions.iter().any(effectful);
        let mut retains = !source.group_expressions.is_empty() || !source.group_sets.is_empty();
        for (field, value) in child.relation.fields.iter().zip(&source.select_list) {
            let count = uses.get(&field.binding).copied().unwrap_or(0);
            let props = properties(input, field.binding);
            if !leaf(value)
                && (count == 0
                    || props.volatile
                    || (!props.safe && (count != 1 || !forwarded.contains(&field.binding)))
                    || (!props.safe && !props.aggregate && parent_effects)
                    || (count > 1 && !props.aggregate))
            {
                return false;
            }
            retains |= props.aggregate && count > 0;
        }
        if has_aggregate(input) && !retains {
            return false;
        }
        substitute(&mut context, child, source);
        let mut exporter = ExpressionExporter::new(&context).with_client(self.client);
        let mut composed = Vec::with_capacity(op.expressions.len());
        for (i, expr) in op.expressions.iter().enumerate() {
            let Ok(value) = exporter.export(expr) else {
                return false;
            };
            composed.push(value.with_alias(field_identifier(i)));
        }
        let QueryNodeKind::Select(source) = &mut child.relation.query.kind else {
            return false;
        };
        if size(&mut composed) > size(&mut select.select_list) + size(&mut source.select_list) {
            return false;
        }
        source.select_list = composed;
        true
    }
}

/// Ordering on a computed value must keep its reference to the result
/// column. Substitution could duplicate work or turn a number into an ordinal.
pub(super) fn compose_order(
    op: &LogicalOperator,
    child: &ExportedChild,
    fields: &[super::ExportField],
    orders: &[crate::expression::BoundOrderByNode],
    context: &mut BindingContext,
) -> bool {
    let Some(source) = scope(child) else { return false };
    let input = &op.children[0];
    let top = matches!(op.kind, LogicalKind::TopN { .. });
    if !child.relation.query.modifiers.is_empty()
        || !eligible(input)
        || fields.len() != source.select_list.len()
        || (top && has_aggregate(input))
    {
        return false;
    }
    if !fields
        .iter()
        .zip(&child.relation.fields)
        .all(|(a, b)| a.binding == b.binding && (!top || properties(input, a.binding).safe))
    {
        return false;
    }
    for order in orders {
        let ExpressionKind::ColumnRef(column) = &semantic(&order.expression).kind else {
            return false;
        };
        let Some(i) = fields.iter().position(|field| field.binding == column.binding) else {
            return false;
        };
        if !matches!(source.select_list[i].kind, ParsedExpressionKind::ColumnRef(_))
            || !properties(input, column.binding).safe
        {
            return false;
        }
    }
    substitute(context, child, source);
    true
}
