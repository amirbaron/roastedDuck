//! DuckDB's `GroupingSetsOptimizer`. Roll up exportable aggregate states
//! through a chain (ROLLUP) or lattice (CUBE). When this is impossible,
//! expose individual grouping sets to the DISTINCT rewrite instead.

use super::{
    Bindings, BranchInput, Error, Expression, ExpressionKind, InputKind, LogicalAggregate, LogicalKind,
    LogicalOperator, LogicalOperatorType, Optimizer, Result, Rewrite, Value, aggregate,
    bind_aggregate_function, column, group_by, new_aggregate, rebound, slot,
};
use roastedduck_planner::expression_binder::export_bound_aggregate;
use roastedduck_planner::operator::GroupingSet;

pub(super) struct Cascade {
    order: Vec<usize>,
    source: Vec<Option<usize>>,
    shared: Vec<bool>,
    exports: Vec<Expression>,
}

impl Cascade {
    pub(super) fn plan(info: &LogicalAggregate, calls: &[Expression]) -> Option<Self> {
        let sets = &info.grouping_sets;
        let mut exports = calls.to_vec();
        for expr in &mut exports {
            let ExpressionKind::Aggregate(call) = &mut expr.kind else {
                return None;
            };
            if call.is_distinct()
                || call.order_bys.is_some()
                || call.function.has_state_destructor
                || call.function.ops.is_state_export()
            {
                return None;
            }
            // A function without an exportable state needs an independent
            // aggregation at each level (e.g. list or string_agg).
            call.function = export_bound_aggregate(call).ok()?;
            expr.return_type = call.function.return_type.clone();
            if !expr.return_type.is_aggregate_state() {
                return None;
            }
        }
        let mut order = (0..sets.len()).collect::<Vec<_>>();
        order.sort_by_key(|&i| std::cmp::Reverse(sets[i].len()));
        let mut source = vec![None; sets.len()];
        let mut shared = vec![false; sets.len()];
        for (pos, &i) in order.iter().enumerate().skip(1) {
            let mut parent = *order[..pos]
                .iter()
                .rev()
                .find(|&&j| sets[i].is_subset(&sets[j]))?;
            // Repeated sets keep their result rows but share their parent.
            if sets[parent] == sets[i] {
                parent = source[parent].unwrap_or(parent);
            }
            source[i] = Some(parent);
            shared[parent] = true;
        }
        Some(Self {
            order,
            source,
            shared,
            exports,
        })
    }

    /// A specialized implementation can lose its logical result type or
    /// change layout after rebinding by name. For example, `sum_no_overflow`
    /// takes an integer even for a DECIMAL sum. Retain the original aggregate
    /// when finalize would lose its scale.
    pub(super) fn can_rebind(&self, optimizer: &Optimizer, originals: &[Expression]) -> Result<bool> {
        for (export, original) in self.exports.iter().zip(originals) {
            let ty = &export.return_type;
            let state = Expression::reference("state", ty.clone(), 0);
            let combined = bind_aggregate_function(optimizer.context(), "combine_aggr", vec![state.clone()])?;
            let call = aggregate(&combined);
            let layout = roastedduck_function::aggregate::export::exportable_layout(
                &call.function,
                call.bind_info.as_ref(),
            )?;
            if &combined.return_type != ty
                || layout.ty != ty.without_alias()
                || optimizer
                    .bind_scalar_function("finalize", vec![state])?
                    .return_type
                    != original.return_type
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn build(
        &self,
        rewrite: &Rewrite<'_>,
        info: &LogicalAggregate,
        child: LogicalOperator,
    ) -> Result<Vec<BranchInput>> {
        let optimizer = rewrite.optimizer;
        let sets = &info.grouping_sets;
        let mut levels: Vec<Option<BranchInput>> = (0..sets.len()).map(|_| None).collect();
        let mut base = Some(child);
        for &i in &self.order {
            let (source, groups, calls) = if let Some(parent) = self.source[i] {
                let level = levels[parent]
                    .as_mut()
                    .ok_or_else(|| Error::internal("Missing grouping set source"))?;
                let (source, _) = level.reader(optimizer)?;
                let bindings = source.column_bindings();
                let mut groups = Vec::with_capacity(sets[i].len());
                for (pos, &index) in sets[parent].iter().enumerate() {
                    if sets[i].contains(&index) {
                        groups.push(column(bindings[pos], &info.groups[index as usize].return_type));
                    }
                }
                let mut calls = Vec::with_capacity(self.exports.len());
                for (pos, export) in self.exports.iter().enumerate() {
                    let state = column(bindings[sets[parent].len() + pos], &export.return_type);
                    calls.push(bind_aggregate_function(
                        optimizer.context(),
                        "combine_aggr",
                        vec![state],
                    )?);
                }
                (source, groups, calls)
            } else {
                let source = base
                    .take()
                    .ok_or_else(|| Error::internal("Repeated grouping set root"))?;
                let groups = sets[i]
                    .iter()
                    .map(|&index| info.groups[index as usize].clone())
                    .collect();
                (source, groups, self.exports.clone())
            };
            let mut aggregate = group_by(source, new_aggregate(optimizer, groups), calls);
            aggregate.estimated_cardinality = rewrite.estimate;
            levels[i] = Some(BranchInput::new(
                optimizer,
                aggregate,
                self.shared[i],
                InputKind::Cascade,
            )?);
        }
        levels
            .into_iter()
            .map(|level| level.ok_or_else(|| Error::internal("Missing grouping set level")))
            .collect()
    }
}

/// UNION ALL aligns each set with the original aggregate layout. A missing
/// grouping column is NULL even when its underlying expression is non-null.
fn project(
    rewrite: &Rewrite<'_>,
    info: &LogicalAggregate,
    set: &GroupingSet,
    source: LogicalOperator,
    cascade: Option<&Cascade>,
) -> Result<LogicalOperator> {
    let bindings = source.column_bindings();
    let mut projection = Vec::new();
    let mut position = 0;
    for (i, group) in info.groups.iter().enumerate() {
        if set.contains(&(i as u64)) {
            projection.push(column(bindings[position], &group.return_type));
            position += 1;
        } else {
            projection.push(Expression::constant(Value::null(group.return_type.clone())));
        }
    }
    for (i, expr) in rewrite.calls.iter().enumerate() {
        let binding = bindings[set.len() + i];
        let value = if let Some(cascade) = cascade {
            let state = column(binding, &cascade.exports[i].return_type);
            rewrite.optimizer.bind_scalar_function("finalize", vec![state])?
        } else {
            column(binding, &expr.return_type)
        };
        projection.push(value);
    }
    for function in &info.grouping_functions {
        let mask = function
            .iter()
            .fold(0_i64, |mask, i| (mask << 1) | i64::from(!set.contains(i)));
        projection.push(Expression::constant(Value::bigint(mask)));
    }
    Ok(LogicalOperator::projection(
        rewrite.optimizer.generate_table_index(),
        projection,
        source,
    ))
}

pub(super) fn rewrite(
    rewrite: &Rewrite<'_>,
    info: &LogicalAggregate,
    child: LogicalOperator,
    replacements: &mut Bindings,
    cascade: Option<&Cascade>,
) -> Result<LogicalOperator> {
    let optimizer = rewrite.optimizer;
    let mut branches = Vec::with_capacity(info.grouping_sets.len());
    let mut definitions = Vec::new();
    if let Some(cascade) = cascade {
        let mut levels = cascade.build(rewrite, info, child)?;
        // Preserve the original order, regardless of the order of computation.
        for (level, set) in levels.iter_mut().zip(&info.grouping_sets) {
            let (source, _) = level.reader(optimizer)?;
            branches.push(project(rewrite, info, set, source, Some(cascade))?);
        }
        for &i in &cascade.order {
            if cascade.shared[i] {
                definitions.push(std::mem::take(&mut levels[i]));
            }
        }
    } else {
        let mut input = BranchInput::new(optimizer, child, true, InputKind::GroupingSets)?;
        for set in &info.grouping_sets {
            let (source, mapping) = input.reader(optimizer)?;
            let groups = set
                .iter()
                .map(|&i| rebound(&info.groups[i as usize], &mapping))
                .collect();
            let calls = rewrite.calls.iter().map(|expr| rebound(expr, &mapping)).collect();
            let mut aggregate = group_by(source, new_aggregate(optimizer, groups), calls);
            aggregate.estimated_cardinality = rewrite.estimate;
            branches.push(project(rewrite, info, set, aggregate, None)?);
        }
        definitions.push(input);
    }
    let table_index = optimizer.generate_table_index();
    let mut column_count = 0;
    for (table, count) in [
        (info.group_index, info.groups.len()),
        (info.aggregate_index, rewrite.calls.len()),
        (info.groupings_index, info.grouping_functions.len()),
    ] {
        for i in 0..count {
            replacements.insert(slot(table, i), slot(table_index, column_count));
            column_count += 1;
        }
    }
    let union = LogicalOperator::new(LogicalKind::SetOperation {
        operator_type: LogicalOperatorType::LogicalUnion,
        table_index,
        column_count: column_count as u64,
        setop_all: true,
        allow_out_of_order: true,
    })
    .with_children(branches);
    definitions
        .into_iter()
        .rev()
        .try_fold(union, |result, input| input.finish(result, rewrite.estimate))
}
