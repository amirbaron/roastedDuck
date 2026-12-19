//! Estimate the join's matches before accounting for null extension.
//! Equality constraints in one ON clause share their connected domains,
//! while independent key components can describe a composite key.

use roastedduck_ast::ExpressionType;
use roastedduck_planner::operator::LogicalComparisonJoin;
use roastedduck_planner::{
    Expression, ExpressionKind, JoinType, LogicalKind, LogicalOperator, LogicalOperatorType,
};
use std::collections::{BTreeMap, HashMap, HashSet};

use super::cardinality_estimator::{EqualityGroups, comparison_denominator, equality_binding, is_equality};
use super::cardinality_value::Product;
use super::relation_statistics::{DEFAULT_SELECTIVITY, DistinctCount, RelationStats};

#[derive(Default)]
struct Pair {
    components: usize,
    largest: u64,
    product: Option<Product>,
}

impl Pair {
    fn add(&mut self, domain: u64) {
        self.components += 1;
        self.largest = self.largest.max(domain);
        self.product = Some(self.product.unwrap_or(Product::ONE) * domain as f64);
    }

    fn denominator(self, cap: u64) -> Product {
        // DuckDB's composite-key heuristic only uses the smaller input's
        // row count if a measured domain is within a factor of eight.
        if self.components > 1 && cap > 0 && cap <= self.largest.saturating_mul(8) {
            Product::new(cap as f64)
        } else {
            self.product.unwrap_or(Product::ONE)
        }
    }
}

fn residuals<'a>(expr: &'a Expression, out: &mut Vec<&'a Expression>) {
    if let ExpressionKind::Conjunction(and) = &expr.kind
        && expr.expression_type == ExpressionType::ConjunctionAnd
    {
        for child in &and.children {
            residuals(child, out);
        }
    } else {
        out.push(expr);
    }
}

pub(super) fn estimate(join: &LogicalComparisonJoin, left: &RelationStats, right: &RelationStats) -> u64 {
    if left.cardinality == 0 || right.cardinality == 0 {
        return left.cardinality;
    }
    let domains = left
        .columns
        .iter()
        .chain(&right.columns)
        .map(|c| (c.binding, c.total))
        .collect::<HashMap<_, _>>();
    let domain = |expr: &Expression| -> Option<DistinctCount> {
        crate::expression_util::column_bindings(expr)
            .into_iter()
            .filter_map(|b| domains.get(&b).copied())
            .reduce(DistinctCount::combine)
    };
    let mut groups = EqualityGroups::default();
    let mut components = Vec::new();
    let mut denominator = Product::ONE;
    for condition in &join.conditions {
        let lhs = &condition.left;
        let rhs = &condition.right;
        let count = match (domain(lhs), domain(rhs)) {
            (Some(a), Some(b)) => a.combine(b),
            (Some(a), None) | (None, Some(a)) => a,
            _ => {
                denominator = denominator * (1.0 / DEFAULT_SELECTIVITY);
                continue;
            }
        }
        .count
        .max(1);
        if is_equality(condition.comparison)
            && let Some(key) = groups.connect(lhs, rhs)
        {
            let pair = (
                equality_binding(lhs).map(|b| b.table_index),
                equality_binding(rhs).map(|b| b.table_index),
            );
            components.push((key, pair, count));
        } else {
            denominator = denominator * comparison_denominator(condition.comparison, count as f64);
        }
    }
    let mut residual = Vec::new();
    if let Some(predicate) = &join.predicate {
        residuals(predicate, &mut residual);
    }
    let mut residual_keys = Vec::new();
    for expr in residual {
        if let ExpressionKind::Comparison(c) = &expr.kind
            && is_equality(expr.expression_type)
            && let Some(key) = groups.connect(&c.left, &c.right)
        {
            residual_keys.push(key);
        } else {
            denominator = denominator * (1.0 / DEFAULT_SELECTIVITY);
        }
    }

    // Same-side equalities can connect keys even after both cross-table
    // conditions have been seen. Select the largest domain per component.
    let mut seen = HashSet::new();
    let mut pairs = BTreeMap::<_, Pair>::new();
    components.sort_by_key(|&(_, _, count)| std::cmp::Reverse(count));
    for (key, pair, count) in components {
        if seen.insert(groups.root(key)) {
            pairs.entry(pair).or_default().add(count);
        }
    }
    for key in residual_keys {
        if seen.insert(groups.root(key)) {
            denominator = denominator * (1.0 / DEFAULT_SELECTIVITY);
        }
    }
    for pair in pairs.into_values() {
        denominator = denominator * pair.denominator(left.cardinality.min(right.cardinality));
    }
    let product = Product::new(left.cardinality as f64) * right.cardinality as f64;
    (product / denominator).rows().max(left.cardinality)
}

/// Consider adjacent joins sharing a preserved input. A projection or
/// aggregate consumes their columns by binding, so swapping the physical
/// order of the independent right inputs leaves its output layout intact.
pub(super) fn order_independent_inputs(op: &mut LogicalOperator) {
    let LogicalKind::ComparisonJoin(upper) = &op.kind else {
        return;
    };
    let [lower_op, new_right] = op.children.as_slice() else {
        return;
    };
    let LogicalKind::ComparisonJoin(lower) = &lower_op.kind else {
        return;
    };
    let [base, old_right] = lower_op.children.as_slice() else {
        return;
    };
    if lower.join_type != JoinType::Left || !matches!(upper.join_type, JoinType::Left | JoinType::Inner) {
        return;
    }
    // An upper predicate using a nullable column cannot move below
    // the join that introduced it. Do not move expressions that could
    // raise an error or run a different number of times.
    let bindings = base.column_bindings();
    let eligible = |join: &LogicalComparisonJoin, other: &LogicalOperator| {
        join.operator_type == LogicalOperatorType::LogicalComparisonJoin
            && join.left_projection_map.is_empty()
            && join.right_projection_map.is_empty()
            && join.predicate.is_none()
            && !join.conditions.is_empty()
            && matches!(&other.kind,LogicalKind::Get(scan) if scan.table.is_some() && scan.sample_options.is_none())
            && join.conditions.iter().all(|c| {
                is_equality(c.comparison)
                    && c.left
                        .as_column_ref()
                        .is_some_and(|b| bindings.contains(&b.binding))
                    && c.right
                        .as_column_ref()
                        .is_some_and(|b| other.column_bindings().contains(&b.binding))
            })
    };
    if !eligible(lower, old_right) || !eligible(upper, new_right) {
        return;
    }
    // Apply a selective inner join before null extension. For independent
    // left joins prefer the smaller build when both preserve the same keys.
    if upper.join_type == JoinType::Left {
        let rows = |op: &LogicalOperator| match &op.kind {
            LogicalKind::Get(scan) => op.estimated_cardinality.or_else(|| scan.table_cardinality()),
            _ => None,
        };
        let (Some(old), Some(new)) = (rows(old_right), rows(new_right)) else {
            return;
        };
        if new >= old {
            return;
        }
    }
    let [below, right] = op.children.as_mut_slice() else {
        return;
    };
    std::mem::swap(&mut below.kind, &mut op.kind);
    std::mem::swap(&mut below.children[1], right);
    below.estimated_cardinality = None;
    op.estimated_cardinality = None;
}
