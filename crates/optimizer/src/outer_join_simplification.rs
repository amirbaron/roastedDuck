//! Simplify outer joins using NULL tests above the join. A rejected
//! NULL-extended row need not be produced. A required NULL on a key that
//! cannot be NULL in a match can instead select the unmatched rows.

use std::collections::HashSet;

use roastedduck_ast::{ExpressionType, JoinType};
use roastedduck_planner::operator::{LogicalComparisonJoin, split_predicates};
use roastedduck_planner::{
    ColumnBinding, Expression, ExpressionKind, LogicalKind, LogicalOperator, LogicalOperatorType,
};
use roastedduck_types::Value;

use crate::expression_util::{cast_is_invertible, visit_column_refs};

type Columns = HashSet<ColumnBinding>;

#[derive(Default)]
struct Constraints {
    // A row cannot survive with NULL here (e.g. an ordinary equality).
    rejected: Columns,
    // A row can survive only with NULL here (IS NULL).
    nulls: Columns,
    // The expression needs the actual value, not just an IS NULL check.
    required: Columns,
    // After converting a join to ANTI, every right column would have
    // been NULL. Recreate these outputs as typed constants on the way up.
    eliminated: Columns,
}

pub(crate) fn simplify(op: &mut LogicalOperator) {
    Constraints::new(op.column_bindings().into_iter().collect()).visit(op);
}

fn require(columns: &mut Columns, expr: &Expression) {
    visit_column_refs(expr, &mut |c| {
        if c.depth == 0 {
            columns.insert(c.binding);
        }
    });
}

fn filters_nulls(comparison: ExpressionType) -> bool {
    !matches!(
        comparison,
        ExpressionType::CompareDistinctFrom | ExpressionType::CompareNotDistinctFrom
    )
}

/// A cast of NULL is NULL. To infer the converse from an IS NULL test,
/// exclude `TRY_CAST` and casts that might lose information.
fn binding(mut expr: &Expression, require_inverse: bool) -> Option<ColumnBinding> {
    while let ExpressionKind::Cast(cast) = &expr.kind {
        if require_inverse
            && (cast.try_cast || !cast_is_invertible(&cast.child.return_type, &expr.return_type))
        {
            return None;
        }
        expr = &cast.child;
    }
    expr.as_column_ref().filter(|c| c.depth == 0).map(|c| c.binding)
}

fn null_test(expr: &Expression) -> Option<ColumnBinding> {
    let ExpressionKind::Operator(test) = &expr.kind else {
        return None;
    };
    if expr.expression_type != ExpressionType::OperatorIsNull {
        return None;
    }
    binding(test.children.first()?, true)
}

impl Constraints {
    fn new(required: Columns) -> Self {
        Self {
            required,
            ..Self::default()
        }
    }

    fn filter(&mut self, expr: &Expression) {
        if let Some(key) = null_test(expr) {
            self.nulls.insert(key);
            return;
        }
        require(&mut self.required, expr);
        match &expr.kind {
            ExpressionKind::Operator(test) if expr.expression_type == ExpressionType::OperatorIsNotNull => {
                self.rejected.extend(binding(&test.children[0], false));
            }
            ExpressionKind::Comparison(c) if filters_nulls(expr.expression_type) => {
                self.rejected.extend(binding(&c.left, false));
                self.rejected.extend(binding(&c.right, false));
            }
            _ => {}
        }
    }

    fn visit(&mut self, op: &mut LogicalOperator) {
        match &mut op.kind {
            LogicalKind::ComparisonJoin(join)
                if join.operator_type == LogicalOperatorType::LogicalComparisonJoin
                    && matches!(
                        join.join_type,
                        JoinType::Inner | JoinType::Semi | JoinType::Left | JoinType::Right | JoinType::Outer
                    ) =>
            {
                self.join(join, &mut op.children);
            }
            LogicalKind::Filter { .. } => {
                split_predicates(&mut op.expressions);
                for expr in &op.expressions {
                    self.filter(expr);
                }
                self.children(&mut op.children);
                op.expressions
                    .retain(|expr| !null_test(expr).is_some_and(|b| self.eliminated.contains(&b)));
            }
            LogicalKind::Projection { table_index } => {
                for (idx, expr) in op.expressions.iter().enumerate() {
                    let Some(input) = expr.as_column_ref() else {
                        require(&mut self.required, expr);
                        continue;
                    };
                    let output = ColumnBinding::new(*table_index, idx as u64);
                    if self.rejected.contains(&output) {
                        self.rejected.insert(input.binding);
                    }
                    if self.nulls.contains(&output) {
                        self.nulls.insert(input.binding);
                    }
                }
                self.children(&mut op.children);
                if self.eliminated.is_empty() {
                    return;
                }
                for (idx, expr) in op.expressions.iter_mut().enumerate() {
                    if expr
                        .as_column_ref()
                        .is_some_and(|input| self.eliminated.contains(&input.binding))
                    {
                        let mut null = Expression::constant(Value::null(expr.return_type.clone()));
                        null.alias = std::mem::take(&mut expr.alias);
                        *expr = null;
                        self.eliminated
                            .insert(ColumnBinding::new(*table_index, idx as u64));
                    }
                }
            }
            LogicalKind::Order { orders, .. } => {
                for order in orders {
                    require(&mut self.required, &order.expression);
                }
                self.children(&mut op.children);
            }
            LogicalKind::TopN { .. } | LogicalKind::Limit { .. } => {
                // Filtering before a limit could change which rows survive.
                let mut required = self.required.clone();
                op.for_each_expression(|expr| require(&mut required, expr));
                Self::new(required).children(&mut op.children);
            }
            LogicalKind::Aggregate(info) => {
                let mut required = Columns::new();
                for expr in info.groups.iter().chain(&op.expressions) {
                    require(&mut required, expr);
                }
                Self::new(required).children(&mut op.children);
            }
            _ => {
                // Start a fresh scope for each unsupported input. Its entire
                // output may be used, including columns consumed by position.
                for child in &mut op.children {
                    roastedduck_common::stack::grow(|| simplify(child));
                }
            }
        }
    }

    fn children(&mut self, children: &mut [LogicalOperator]) {
        for child in children {
            roastedduck_common::stack::grow(|| self.visit(child));
        }
    }

    fn join(&mut self, join: &mut LogicalComparisonJoin, children: &mut [LogicalOperator]) {
        let mut eliminated = Vec::new();
        if matches!(join.join_type, JoinType::Left | JoinType::Right | JoinType::Outer) {
            let left = children[0].column_bindings();
            let right = children[1].column_bindings();
            if join.join_type == JoinType::Left && self.can_use_anti(join, &right) {
                join.join_type = JoinType::Anti;
                eliminated.clone_from(&right);
            } else {
                // Rejecting a NULL from one side excludes unmatched rows
                // from the opposite side.
                let keep_left =
                    join.join_type != JoinType::Right && !right.iter().any(|b| self.rejected.contains(b));
                let keep_right =
                    join.join_type != JoinType::Left && !left.iter().any(|b| self.rejected.contains(b));
                join.join_type = match (keep_left, keep_right) {
                    (true, true) => JoinType::Outer,
                    (true, false) => JoinType::Left,
                    (false, true) => JoinType::Right,
                    (false, false) => JoinType::Inner,
                };
            }
            // A NULL required above an outer join can be introduced by the
            // join itself. It need not be present in the underlying scan.
            if matches!(join.join_type, JoinType::Outer | JoinType::Left | JoinType::Anti) {
                for key in right {
                    self.nulls.remove(&key);
                }
            }
            if matches!(join.join_type, JoinType::Outer | JoinType::Right) {
                for key in left {
                    self.nulls.remove(&key);
                }
            }
        }
        for condition in &join.conditions {
            require(&mut self.required, &condition.left);
            require(&mut self.required, &condition.right);
            if matches!(join.join_type, JoinType::Inner | JoinType::Semi)
                && filters_nulls(condition.comparison)
            {
                self.rejected.extend(binding(&condition.left, false));
                self.rejected.extend(binding(&condition.right, false));
            }
        }
        if let Some(predicate) = &join.predicate {
            require(&mut self.required, predicate);
        }
        self.children(children);
        self.eliminated.extend(eliminated);
    }

    fn can_use_anti(&self, join: &LogicalComparisonJoin, right: &[ColumnBinding]) -> bool {
        if join.predicate.is_some()
            || self.nulls.is_empty()
            || right.iter().any(|b| self.required.contains(b))
        {
            return false;
        }
        join.conditions.iter().any(|c| {
            filters_nulls(c.comparison)
                && binding(&c.right, false).is_some_and(|b| self.nulls.contains(&b) && right.contains(&b))
        })
    }
}
