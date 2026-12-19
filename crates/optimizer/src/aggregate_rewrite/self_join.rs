//! Replace a self-join looking for two different values of a key with
//! `GROUP BY key HAVING min(value) <> max(value)`. This preserves the set of
//! keys. All readers must ignore the number of matching pairs.

use super::{
    ColumnBinding, Expression, ExpressionKind, LogicalKind, LogicalOperator, LogicalOperatorType,
    LogicalType, Optimizer, Result, Value, bind_aggregate_function, column, group_by, new_aggregate, slot,
};
use crate::expression_util::visit_column_refs;
use roastedduck_ast::{ExpressionType, JoinType};
use roastedduck_planner::DistinctType;
use roastedduck_planner::operator::LogicalGet;
use roastedduck_types::LogicalTypeId;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Default)]
struct Usage {
    live: HashSet<ColumnBinding>,
    readers: HashMap<u64, Vec<(u64, bool)>>,
}

pub(crate) fn optimize(optimizer: &Optimizer, plan: &mut LogicalOperator) -> Result<()> {
    Usage::default().visit(optimizer, plan, false)
}

fn ignores_duplicates(op: &LogicalOperator) -> bool {
    let LogicalKind::Aggregate(info) = &op.kind else {
        return false;
    };
    !info.groups.iter().any(Expression::is_volatile)
        && op.expressions.iter().all(|expr| {
            let ExpressionKind::Aggregate(call) = &expr.kind else {
                return false;
            };
            !expr.is_volatile()
                && (call.is_distinct()
                    || (matches!(&*call.function.name, "min" | "max") && call.children.len() == 1))
        })
}

impl Usage {
    fn read(&mut self, expr: &Expression) {
        visit_column_refs(expr, &mut |c| {
            self.live.insert(c.binding);
        });
    }

    /// Visit consumers before definitions, so the live columns and duplicate
    /// requirements of every CTE reader are known before touching the join.
    fn visit(&mut self, optimizer: &Optimizer, op: &mut LogicalOperator, ignores: bool) -> Result<()> {
        if let LogicalKind::MaterializedCte { table_index, .. } = op.kind
            && let [definition, consumer] = op.children.as_mut_slice()
        {
            roastedduck_common::stack::grow(|| self.visit(optimizer, consumer, ignores))?;
            let readers = self.readers.remove(&table_index).unwrap_or_default();
            let all = !readers.is_empty() && readers.iter().all(|r| r.1);
            if all && let LogicalKind::Projection { table_index } = definition.kind {
                for idx in 0..definition.expressions.len() {
                    if readers
                        .iter()
                        .any(|&(reader, _)| self.live.contains(&slot(reader, idx)))
                    {
                        self.live.insert(slot(table_index, idx));
                    }
                }
            }
            return roastedduck_common::stack::grow(|| self.visit(optimizer, definition, all));
        }
        if let LogicalKind::CteRef {
            cte_index,
            table_index,
            ..
        } = op.kind
        {
            self.readers
                .entry(cte_index)
                .or_default()
                .push((table_index, ignores));
            return Ok(());
        }
        if ignores && let LogicalKind::Projection { table_index } = op.kind {
            // An inlined identity projection names even the unused columns.
            // Only follow expressions whose results are actually consumed.
            let read = op
                .expressions
                .iter()
                .enumerate()
                .map(|(i, _)| self.live.contains(&slot(table_index, i)))
                .collect::<Vec<_>>();
            for (expr, &used) in op.expressions.iter().zip(&read) {
                if used {
                    self.read(expr);
                }
            }
            if let Some(candidate) = Candidate::find(op, &read) {
                return candidate.apply(optimizer, op);
            }
        } else {
            op.for_each_expression(|expr| self.read(expr));
        }
        let mut sides = [false; 2];
        match &op.kind {
            LogicalKind::Projection { .. } | LogicalKind::Filter { .. } => {
                sides[0] = ignores && !op.expressions.iter().any(Expression::is_volatile);
            }
            LogicalKind::Aggregate(_) => sides[0] = ignores_duplicates(op),
            LogicalKind::Distinct {
                distinct_type,
                distinct_targets,
                ..
            } => {
                if *distinct_type == DistinctType::DistinctOn || distinct_targets.is_empty() {
                    self.live.extend(op.children[0].column_bindings());
                }
                sides[0] = true;
            }
            LogicalKind::CrossProduct => sides = [ignores; 2],
            LogicalKind::ComparisonJoin(_) | LogicalKind::AnyJoin { .. }
                if matches!(
                    op.operator_type(),
                    LogicalOperatorType::LogicalComparisonJoin | LogicalOperatorType::LogicalAnyJoin
                ) =>
            {
                let mut volatile = false;
                op.for_each_expression(|e| volatile |= e.is_volatile());
                if !volatile {
                    sides = match op.join_type() {
                        Some(JoinType::Inner) => [ignores; 2],
                        Some(JoinType::Semi | JoinType::Anti | JoinType::Mark) => [ignores, true],
                        Some(JoinType::RightSemi | JoinType::RightAnti) => [true, ignores],
                        _ => [false; 2],
                    };
                }
            }
            _ => {}
        }
        for (i, child) in op.children.iter_mut().enumerate() {
            roastedduck_common::stack::grow(|| {
                self.visit(optimizer, child, sides.get(i).copied().unwrap_or(false))
            })?;
        }
        Ok(())
    }
}

fn plain(get: &LogicalGet) -> bool {
    get.table_filters.is_empty()
        && get.dynamic_filters.is_none()
        && get.sample_options.is_none()
        && get.ordinality_index.is_none()
        && get.projected_input.is_empty()
}

fn same_relation(left: &LogicalGet, right: &LogicalGet) -> bool {
    // Table functions without a repeatability guarantee can change between scans.
    plain(left)
        && plain(right)
        && left.function.name == right.function.name
        && left.parameters == right.parameters
        && left.named_parameters == right.named_parameters
        && matches!((&left.table,&right.table),(Some(a),Some(b)) if Arc::ptr_eq(a,b))
}

#[derive(PartialEq)]
struct Pair {
    index: u64,
    left: ColumnBinding,
    right: ColumnBinding,
    ty: LogicalType,
}

fn stored_column(get: &LogicalGet, binding: ColumnBinding) -> Option<u64> {
    if binding.table_index != get.table_index {
        return None;
    }
    let id = get.column_ids.get(binding.column_index as usize)?;
    (id.has_primary_index()
        && !id.is_row_id_column()
        && !id.has_children()
        && id.index < get.returned_types.len() as u64)
        .then_some(id.index)
}

#[derive(Default)]
struct Conditions {
    keys: Vec<Pair>,
    difference: Option<Pair>,
}

impl Conditions {
    fn classify(
        &mut self,
        scans: [&LogicalGet; 2],
        comparison: ExpressionType,
        left: &Expression,
        right: &Expression,
    ) -> Option<()> {
        let ty = &left.return_type;
        if *ty != right.return_type || !(ty.is_integral() || ty.id() == LogicalTypeId::Date) {
            return None;
        }
        let mut lhs = left.as_column_ref()?.binding;
        let mut rhs = right.as_column_ref()?.binding;
        if lhs.table_index == scans[1].table_index {
            std::mem::swap(&mut lhs, &mut rhs);
        }
        let index = stored_column(scans[0], lhs)?;
        if stored_column(scans[1], rhs)? != index {
            return None;
        }
        let pair = Pair {
            index,
            left: lhs,
            right: rhs,
            ty: ty.clone(),
        };
        match comparison {
            ExpressionType::CompareEqual => {
                if let Some(known) = self.keys.iter().find(|p| p.index == index) {
                    return (*known == pair).then_some(());
                }
                self.keys.push(pair);
            }
            ExpressionType::CompareNotequal => {
                if self.difference.as_ref().is_some_and(|known| *known != pair) {
                    return None;
                }
                self.difference = Some(pair);
            }
            _ => return None,
        }
        Some(())
    }

    fn predicate(&mut self, scans: [&LogicalGet; 2], expr: &Expression) -> Option<()> {
        match &expr.kind {
            ExpressionKind::Conjunction(and) if expr.expression_type == ExpressionType::ConjunctionAnd => {
                for child in &and.children {
                    self.predicate(scans, child)?;
                }
                Some(())
            }
            ExpressionKind::Comparison(c) => self.classify(scans, expr.expression_type, &c.left, &c.right),
            _ => None,
        }
    }
}

struct Candidate {
    keys: Vec<Pair>,
    difference: Pair,
    outputs: Vec<Option<usize>>,
    depth: usize,
}

impl Candidate {
    fn find(op: &LogicalOperator, read: &[bool]) -> Option<Self> {
        let mut join = op.children.first()?;
        let mut filters = Vec::new();
        while let LogicalKind::Filter { projection_map } = &join.kind {
            if !projection_map.is_empty() {
                return None;
            }
            filters.push(&join.expressions);
            join = join.children.first()?;
        }
        let [a, b] = join.children.as_slice() else {
            return None;
        };
        let (LogicalKind::Get(left), LogicalKind::Get(right)) = (&a.kind, &b.kind) else {
            return None;
        };
        if !a.children.is_empty() || !b.children.is_empty() || !same_relation(left, right) {
            return None;
        }
        let scans = [left.as_ref(), right.as_ref()];
        let mut conditions = Conditions::default();
        for expr in filters.iter().flat_map(|f| f.iter()) {
            conditions.predicate(scans, expr)?;
        }
        match &join.kind {
            LogicalKind::ComparisonJoin(info)
                if info.operator_type == LogicalOperatorType::LogicalComparisonJoin
                    && info.join_type == JoinType::Inner
                    && info.left_projection_map.is_empty()
                    && info.right_projection_map.is_empty()
                    && info.predicate.is_none() =>
            {
                for cond in &info.conditions {
                    conditions.classify(scans, cond.comparison, &cond.left, &cond.right)?;
                }
            }
            LogicalKind::CrossProduct => {}
            _ => return None,
        }
        let keys = conditions.keys;
        let difference = conditions.difference?;
        if keys.is_empty() || keys.iter().any(|k| k.index == difference.index) {
            return None;
        }
        let mut outputs = Vec::with_capacity(read.len());
        for (&used, expr) in read.iter().zip(&op.expressions) {
            if used {
                let binding = expr.as_column_ref()?.binding;
                outputs.push(Some(
                    keys.iter()
                        .position(|p| p.left == binding || p.right == binding)?,
                ));
            } else {
                outputs.push(None);
            }
        }
        Some(Self {
            keys,
            difference,
            outputs,
            depth: filters.len(),
        })
    }

    fn apply(self, optimizer: &Optimizer, op: &mut LogicalOperator) -> Result<()> {
        let value = column(self.difference.left, &self.difference.ty);
        let bounds = vec![
            bind_aggregate_function(optimizer.context(), "min", vec![value.clone()])?,
            bind_aggregate_function(optimizer.context(), "max", vec![value])?,
        ];
        let mut join = &mut op.children[0];
        for _ in 0..self.depth {
            join = &mut join.children[0];
        }
        let scan = join.children.remove(0);
        let groups: Vec<_> = self.keys.iter().map(|k| column(k.left, &k.ty)).collect();
        // NULL keys cannot join on '='. Retaining one would turn a false
        // membership test into UNKNOWN, including for NOT IN.
        let checks = groups
            .iter()
            .map(|key| {
                Expression::operator(
                    ExpressionType::OperatorIsNotNull,
                    LogicalType::BOOLEAN,
                    vec![key.clone()],
                )
            })
            .collect();
        let input = LogicalOperator::new(LogicalKind::Filter {
            projection_map: vec![],
        })
        .with_expressions(checks)
        .with_children(vec![scan]);
        let mut info = new_aggregate(optimizer, groups);
        info.grouping_sets.push((0..self.keys.len() as u64).collect());
        let having = Expression::comparison(
            ExpressionType::CompareNotequal,
            column(slot(info.aggregate_index, 0), &self.difference.ty),
            column(slot(info.aggregate_index, 1), &self.difference.ty),
        );
        for (expr, output) in op.expressions.iter_mut().zip(self.outputs) {
            let mut replacement = match output {
                Some(i) => column(slot(info.group_index, i), &expr.return_type),
                None => Expression::constant(Value::null(expr.return_type.clone())),
            };
            replacement.alias = std::mem::take(&mut expr.alias);
            *expr = replacement;
        }
        op.children[0] = LogicalOperator::filter(having, group_by(input, info, bounds));
        op.resolve_operator_types()
    }
}
