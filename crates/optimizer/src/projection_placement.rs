//! Computing expressions where the fewest values pass through the joins (DuckDB's
//! `ProjectionPlacementOptimizer`). An expression can move above inner joins that reduce its
//! input, or below inner joins that multiply it, if that lowers the estimated bytes it reads,
//! writes and carries.

use std::collections::{HashMap, HashSet};

use roastedduck_ast::JoinType;
use roastedduck_common::{Error, Result};
use roastedduck_planner::binding_rewrite::{
    BindingReplacementGraph, ColumnBindingRewrite, projection_map_mut, remap_projection_map,
};
use roastedduck_planner::expression::can_throw;
use roastedduck_planner::{
    ColumnBinding, Expression, ExpressionKind, LogicalKind, LogicalOperator, LogicalOperatorType,
};
use roastedduck_storage::statistics::BaseStatistics;
use roastedduck_types::{LogicalType, PhysicalType};

use crate::column_binding_replacer::{ColumnBindingReplacer, ReplacementBinding};
use crate::expression_heuristics::cost;
use crate::optimizer::Optimizer;

/// A placement has to cost less than this share of the current one.
const MINIMUM_COST_RATIO: f64 = 0.75;

type Statistics = HashMap<ColumnBinding, BaseStatistics>;

/// Moves the expressions of the projections in `plan` to their cheapest place.
pub fn place_projections(
    optimizer: &Optimizer,
    statistics: &mut Statistics,
    plan: &mut LogicalOperator,
) -> Result<()> {
    // The joins may be new: a lift restores their columns by type.
    plan.resolve_operator_types()?;
    let mut path = Vec::new();
    while let Some(lift) = find_lift(plan, plan, &mut path, statistics) {
        apply_lift(optimizer, statistics, plan, &path, lift)?;
        plan.resolve_operator_types()?;
        path.clear();
    }
    push_down(optimizer, statistics, plan)?;
    plan.resolve_operator_types()
}

/// The operator reached from `root` through the children at `path`.
fn node<'a>(root: &'a LogicalOperator, path: &[usize]) -> &'a LogicalOperator {
    path.iter().fold(root, |op, &child| &op.children[child])
}

fn node_mut<'a>(root: &'a mut LogicalOperator, path: &[usize]) -> &'a mut LogicalOperator {
    path.iter().fold(root, |op, &child| &mut op.children[child])
}

/// The table index of a projection.
const fn projection_index(op: &LogicalOperator) -> Option<u64> {
    match op.kind {
        LogicalKind::Projection { table_index } => Some(table_index),
        _ => None,
    }
}

fn is_inner_join(op: &LogicalOperator) -> bool {
    matches!(
        op.operator_type(),
        LogicalOperatorType::LogicalComparisonJoin | LogicalOperatorType::LogicalAnyJoin
    ) && op.join_type() == Some(JoinType::Inner)
}

/// The binding of a reference to a column of this query level.
fn local_binding(expression: &Expression) -> Option<ColumnBinding> {
    match &expression.kind {
        ExpressionKind::ColumnRef(column) if column.depth == 0 => Some(column.binding),
        _ => None,
    }
}

/// Calls `callback` for every column reference in `expression`.
fn for_each_column<'a>(expression: &'a Expression, callback: &mut impl FnMut(&'a Expression)) {
    if matches!(expression.kind, ExpressionKind::ColumnRef(_)) {
        callback(expression);
    }
    for child in expression.children() {
        for_each_column(child, callback);
    }
}

/// The bindings of this query level that `expression` reads.
fn read_bindings(expression: &Expression) -> HashSet<ColumnBinding> {
    let mut result = HashSet::new();
    for_each_column(expression, &mut |column| result.extend(local_binding(column)));
    result
}

fn reads_any(op: &LogicalOperator, bindings: &HashSet<ColumnBinding>) -> bool {
    let mut result = false;
    op.for_each_expression(|expression| {
        result = result || !read_bindings(expression).is_disjoint(bindings);
    });
    result
}

/// Gives `target` the statistics of `source`, if it has any.
fn copy_statistics(statistics: &mut Statistics, source: ColumnBinding, target: ColumnBinding) {
    if let Some(stats) = statistics.get(&source).cloned() {
        statistics.insert(target, stats);
    }
}

/// The bytes a value of a column takes at most. A string is only costed if statistics know the
/// longest one.
fn column_width(binding: ColumnBinding, ty: &LogicalType, statistics: &Statistics) -> Option<f64> {
    let physical = ty.physical_type();
    let size = physical.size() as f64;
    match physical {
        PhysicalType::Varchar => {
            let strings = statistics.get(&binding)?.string()?;
            strings
                .has_max_string_length
                .then(|| size + f64::from(strings.max_string_length))
        }
        PhysicalType::Struct | PhysicalType::List | PhysicalType::Array => None,
        _ => Some(size),
    }
}

/// A column an expression reads.
struct Input {
    binding: ColumnBinding,
    ty: LogicalType,
    width: f64,
}

/// The distinct columns `expression` reads. `None` if it reads none or their width is unknown.
fn inputs(expression: &Expression, statistics: &Statistics) -> Option<Vec<Input>> {
    let mut columns = Vec::new();
    for_each_column(expression, &mut |column| columns.push(column));
    let mut result: Vec<Input> = Vec::new();
    for column in columns {
        let binding = local_binding(column)?;
        if result.iter().any(|input| input.binding == binding) {
            continue;
        }
        result.push(Input {
            binding,
            ty: column.return_type.clone(),
            width: column_width(binding, &column.return_type, statistics)?,
        });
    }
    (!result.is_empty()).then_some(result)
}

/// How many expressions of a projection read each column.
fn count_readers(projection: &LogicalOperator) -> HashMap<ColumnBinding, usize> {
    let mut result = HashMap::new();
    for expression in &projection.expressions {
        for binding in read_bindings(expression) {
            *result.entry(binding).or_default() += 1;
        }
    }
    result
}

/// What evaluating an expression of a projection costs.
struct Evaluation {
    inputs: Vec<Input>,
    input_width: f64,
    /// The width of the inputs that no other expression of the projection reads.
    exclusive_input_width: f64,
    cost: f64,
}

/// The evaluation of `expression` in a projection, or `None` if it has to stay where it is.
fn evaluation(
    expression: &Expression,
    statistics: &Statistics,
    readers: &HashMap<ColumnBinding, usize>,
) -> Option<Evaluation> {
    if matches!(expression.kind, ExpressionKind::ColumnRef(_))
        || expression.is_volatile()
        || can_throw(expression)
    {
        return None;
    }
    let inputs = inputs(expression, statistics)?;
    Some(Evaluation {
        input_width: inputs.iter().map(|input| input.width).sum(),
        exclusive_input_width: inputs
            .iter()
            .filter(|input| readers.get(&input.binding).is_none_or(|&count| count <= 1))
            .map(|input| input.width)
            .sum(),
        cost: cost(expression) as f64,
        inputs,
    })
}

/// Makes `op` pass on `binding` of its child, if it selects columns.
fn expose_binding(op: &mut LogicalOperator, child_index: usize, binding: ColumnBinding) -> Result<()> {
    let position = op.children[child_index]
        .column_bindings()
        .iter()
        .position(|&candidate| candidate == binding)
        .ok_or_else(|| lost(binding))? as u64;
    if let Some(map) = projection_map_mut(op, child_index)
        && !map.is_empty()
        && !map.contains(&position)
    {
        map.push(position);
    }
    Ok(())
}

fn lost(binding: ColumnBinding) -> Error {
    Error::internal(format!(
        "Projection placement lost binding #[{}.{}]",
        binding.table_index, binding.column_index
    ))
}

/// An operator an expression moves past on its way up.
struct LiftStep {
    output_bindings: Vec<ColumnBinding>,
    /// The outputs that carry the expression's result.
    result_bindings: HashSet<ColumnBinding>,
}

/// Moving an expression of a projection above one or more joins.
struct Lift {
    expression_index: usize,
    inputs: Vec<Input>,
    /// The operators to pass, the last of which is the join the expression ends up above.
    steps: Vec<LiftStep>,
    target_types: Vec<LogicalType>,
}

/// The first expression below `op` that is worth lifting. `path` leads to `op` and, on
/// success, to the projection that has the expression.
fn find_lift(
    root: &LogicalOperator,
    op: &LogicalOperator,
    path: &mut Vec<usize>,
    statistics: &Statistics,
) -> Option<Lift> {
    for (index, child) in op.children.iter().enumerate() {
        path.push(index);
        let lift = find_lift(root, child, path, statistics);
        if lift.is_some() {
            return lift;
        }
        path.pop();
    }
    projection_index(op)?;
    let readers = count_readers(op);
    (0..op.expressions.len())
        .find_map(|index| find_expression_lift(root, path, op, index, statistics, &readers))
}

/// The outputs of `op` that carry a value of `current`, or `None` if `op` uses the value.
fn trace_result(op: &LogicalOperator, current: &HashSet<ColumnBinding>) -> Option<HashSet<ColumnBinding>> {
    let result: HashSet<ColumnBinding> = if let Some(table_index) = projection_index(op) {
        let mut outputs = HashSet::new();
        for (index, expression) in op.expressions.iter().enumerate() {
            if read_bindings(expression).is_disjoint(current) {
                continue;
            }
            local_binding(expression)?;
            outputs.insert(ColumnBinding::new(table_index, index as u64));
        }
        outputs
    } else {
        let passes = op.operator_type() == LogicalOperatorType::LogicalFilter
            || (is_inner_join(op) && op.estimated_cardinality.is_some());
        if !passes || reads_any(op, current) {
            return None;
        }
        op.column_bindings()
            .into_iter()
            .filter(|binding| current.contains(binding))
            .collect()
    };
    (!result.is_empty()).then_some(result)
}

fn find_expression_lift(
    root: &LogicalOperator,
    path: &[usize],
    projection: &LogicalOperator,
    expression_index: usize,
    statistics: &Statistics,
    readers: &HashMap<ColumnBinding, usize>,
) -> Option<Lift> {
    struct Candidate {
        steps: usize,
        /// Rows above the join.
        cardinality: f64,
        /// Rows of this and all lower joins.
        transported: f64,
    }

    let source_cardinality = projection.children[0].estimated_cardinality? as f64;
    let expression = &projection.expressions[expression_index];
    let evaluation = evaluation(expression, statistics, readers)?;

    let source = ColumnBinding::new(projection_index(projection)?, expression_index as u64);
    let mut current = HashSet::from([source]);
    let mut steps: Vec<LiftStep> = Vec::new();
    let mut candidates: Vec<Candidate> = Vec::new();
    let mut transported = 0.0;
    for depth in (0..path.len()).rev() {
        let op = node(root, &path[..depth]);
        let Some(result) = trace_result(op, &current) else {
            break;
        };
        steps.push(LiftStep {
            output_bindings: op.column_bindings(),
            result_bindings: result.clone(),
        });
        current = result;
        if is_inner_join(op) {
            let cardinality = op.estimated_cardinality? as f64;
            transported += cardinality;
            candidates.push(Candidate {
                steps: steps.len(),
                cardinality,
                transported,
            });
        }
    }

    let output_width = column_width(source, &expression.return_type, statistics).or_else(|| {
        candidates
            .iter()
            .flat_map(|candidate| &steps[candidate.steps - 1].result_bindings)
            .find_map(|&binding| column_width(binding, &expression.return_type, statistics))
    })?;
    let evaluation_width = evaluation.input_width + output_width + evaluation.cost;
    let current_cost = source_cardinality * evaluation_width + transported * output_width;
    if current_cost == 0.0 {
        return None;
    }
    let mut best_cost = current_cost * MINIMUM_COST_RATIO;
    let mut best = None;
    for candidate in &candidates {
        let candidate_cost = candidate.cardinality * evaluation_width
            + candidate.transported * evaluation.exclusive_input_width
            + (transported - candidate.transported) * output_width;
        if candidate_cost < best_cost {
            best_cost = candidate_cost;
            best = Some(candidate.steps);
        }
    }
    let best = best?;
    steps.truncate(best);
    Some(Lift {
        expression_index,
        inputs: evaluation.inputs,
        steps,
        target_types: node(root, &path[..path.len() - best]).types.clone(),
    })
}

/// An input of a lifted expression on its way up.
struct Dependency {
    original: ColumnBinding,
    current: ColumnBinding,
    ty: LogicalType,
}

/// The bindings that rebuilt projections moved, resolved through later moves.
#[derive(Default)]
struct Moved(HashMap<ColumnBinding, ColumnBinding>);

impl Moved {
    fn resolve(&self, binding: ColumnBinding) -> ColumnBinding {
        // Every move leads to a new table index, so there are no cycles.
        let mut result = binding;
        while let Some(&next) = self.0.get(&result) {
            result = next;
        }
        result
    }
}

/// Gives a projection a new table index, leaves out the outputs `removed` and adds the
/// dependencies it does not pass on yet. References to the old outputs are only recorded in
/// `moved`: the projection maps above are not consistent until the expression is placed.
fn rebuild_projection(
    optimizer: &Optimizer,
    statistics: &mut Statistics,
    projection: &mut LogicalOperator,
    removed: &HashSet<ColumnBinding>,
    dependencies: &mut [Dependency],
    moved: &mut Moved,
) {
    let old_bindings = projection.column_bindings();
    let table_index = optimizer.generate_table_index();
    let binding = |index: usize| ColumnBinding::new(table_index, index as u64);
    let mut expressions = Vec::with_capacity(projection.expressions.len());
    let mut passed_on: Vec<Option<usize>> = vec![None; dependencies.len()];
    for (old_binding, expression) in old_bindings
        .into_iter()
        .zip(std::mem::take(&mut projection.expressions))
    {
        if removed.contains(&old_binding) {
            continue;
        }
        let new_index = expressions.len();
        if let Some(column) = local_binding(&expression).map(|column| moved.resolve(column)) {
            for (dependency, position) in dependencies.iter().zip(&mut passed_on) {
                if position.is_none()
                    && dependency.current == column
                    && dependency.ty == expression.return_type
                {
                    *position = Some(new_index);
                }
            }
        }
        expressions.push(expression);
        moved.0.insert(old_binding, binding(new_index));
        copy_statistics(statistics, old_binding, binding(new_index));
    }
    for (dependency, position) in dependencies.iter_mut().zip(passed_on) {
        let index = position.unwrap_or_else(|| {
            expressions.push(Expression::column_ref(
                "",
                dependency.ty.clone(),
                dependency.current,
                0,
            ));
            expressions.len() - 1
        });
        copy_statistics(statistics, dependency.current, binding(index));
        dependency.current = binding(index);
    }
    projection.kind = LogicalKind::Projection { table_index };
    projection.expressions = expressions;
}

/// Moves an expression of the projection at `path` above the join of the last step.
fn apply_lift(
    optimizer: &Optimizer,
    statistics: &mut Statistics,
    root: &mut LogicalOperator,
    path: &[usize],
    lift: Lift,
) -> Result<()> {
    let source = node_mut(root, path);
    let lowest_rebuilt = source.node_id();
    let mut old_bindings = source.column_bindings();
    let source_binding = old_bindings[lift.expression_index];
    let mut expression = source.expressions[lift.expression_index].clone();
    let mut dependencies: Vec<Dependency> = lift
        .inputs
        .into_iter()
        .map(|input| Dependency {
            original: input.binding,
            current: input.binding,
            ty: input.ty,
        })
        .collect();
    let mut moved = Moved::default();
    rebuild_projection(
        optimizer,
        statistics,
        source,
        &HashSet::from([source_binding]),
        &mut dependencies,
        &mut moved,
    );
    let mut new_bindings = source.column_bindings();

    // Pass the inputs of the expression on instead of its result.
    let mut target_depth = path.len();
    for step in &lift.steps {
        target_depth -= 1;
        let child_index = path[target_depth];
        let op = node_mut(root, &path[..target_depth]);
        if let Some(map) = projection_map_mut(op, child_index) {
            remap_projection_map(map, &old_bindings, &new_bindings);
        }
        if projection_index(op).is_some() {
            rebuild_projection(
                optimizer,
                statistics,
                op,
                &step.result_bindings,
                &mut dependencies,
                &mut moved,
            );
        } else {
            for dependency in &dependencies {
                expose_binding(op, child_index, dependency.current)?;
            }
        }
        old_bindings.clone_from(&step.output_bindings);
        new_bindings = op.column_bindings();
    }
    let target_step = lift
        .steps
        .last()
        .ok_or_else(|| Error::internal("Projection placement without a join to lift above"))?;
    let targets = &target_step.output_bindings;

    // Above the join, one projection computes the expression and a second one restores the
    // columns the join had.
    let mut inputs = ColumnBindingReplacer::default();
    for dependency in &dependencies {
        inputs
            .replacement_bindings
            .push(ReplacementBinding::new(dependency.original, dependency.current));
    }
    inputs.visit_expression(&mut expression);
    let expression_type = expression.return_type.clone();
    let target = node_mut(root, &path[..target_depth]);
    target.resolve_operator_types()?;
    let compute_index = optimizer.generate_table_index();
    let restore_index = optimizer.generate_table_index();
    let available: HashMap<ColumnBinding, LogicalType> = target
        .column_bindings()
        .into_iter()
        .zip(target.types.iter().cloned())
        .collect();
    let mut compute = Vec::new();
    let mut compute_positions: HashMap<ColumnBinding, usize> = HashMap::new();
    let mut restore_positions = Vec::with_capacity(targets.len());
    for &binding in targets {
        if target_step.result_bindings.contains(&binding) {
            restore_positions.push(None);
            continue;
        }
        let current = moved.resolve(binding);
        let ty = available.get(&current).ok_or_else(|| lost(current))?;
        let position = *compute_positions.entry(current).or_insert_with(|| {
            compute.push(Expression::column_ref("", ty.clone(), current, 0));
            compute.len() - 1
        });
        restore_positions.push(Some(position));
    }
    let result_position = compute.len();
    compute.push(expression);
    let compute_binding = |position: Option<usize>| {
        ColumnBinding::new(compute_index, position.unwrap_or(result_position) as u64)
    };
    let restore = restore_positions
        .iter()
        .zip(lift.target_types)
        .map(|(&position, ty)| {
            let ty = if position.is_none() {
                expression_type.clone()
            } else {
                ty
            };
            Expression::column_ref("", ty, compute_binding(position), 0)
        })
        .collect();

    let cardinality = target.estimated_cardinality;
    let join = std::mem::replace(
        target,
        LogicalOperator::new(LogicalKind::DummyScan { table_index: 0 }),
    );
    let mut computed = LogicalOperator::projection(compute_index, compute, join);
    computed.estimated_cardinality = cardinality;
    let mut restored = LogicalOperator::projection(restore_index, restore, computed);
    restored.estimated_cardinality = cardinality;
    let restored_id = restored.node_id();
    *target = restored;

    for (&input, &position) in &compute_positions {
        copy_statistics(statistics, input, compute_binding(Some(position)));
    }
    copy_statistics(statistics, source_binding, compute_binding(None));

    // The layout above the join is what it was, so the references can follow.
    let mut rebuilt = ColumnBindingReplacer::default();
    for &old in moved.0.keys() {
        rebuilt
            .replacement_bindings
            .push(ReplacementBinding::new(old, moved.resolve(old)));
    }
    rebuilt.visit_operator_until(root, Some(lowest_rebuilt));
    let mut above = ColumnBindingReplacer::default();
    for (index, (&old, &position)) in targets.iter().zip(&restore_positions).enumerate() {
        let restored = ColumnBinding::new(restore_index, index as u64);
        above
            .replacement_bindings
            .push(ReplacementBinding::new(old, restored));
        let current = moved.resolve(old);
        if position.is_some() && current != old {
            above
                .replacement_bindings
                .push(ReplacementBinding::new(current, restored));
        }
        copy_statistics(statistics, compute_binding(position), restored);
    }
    above.visit_operator_until(root, Some(restored_id));
    Ok(())
}

/// Moving an expression of a projection below one or more joins.
struct Placement {
    expression_index: usize,
    /// The children to follow from the projection's child to the new place.
    path: Vec<usize>,
    /// The expression in terms of the columns there.
    expression: Expression,
}

/// Pushes the expressions of the projections in `op` below joins, children first.
fn push_down(optimizer: &Optimizer, statistics: &mut Statistics, op: &mut LogicalOperator) -> Result<()> {
    for child in &mut op.children {
        push_down(optimizer, statistics, child)?;
    }
    if projection_index(op).is_none() {
        return Ok(());
    }
    loop {
        let readers = count_readers(op);
        let mut group: Vec<Placement> = Vec::new();
        for index in 0..op.expressions.len() {
            if let Some(placement) = find_placement(op, index, statistics, &readers)
                && group.first().is_none_or(|first| first.path == placement.path)
            {
                group.push(placement);
            }
        }
        if group.is_empty() {
            return Ok(());
        }
        apply_placements(optimizer, statistics, op, group)?;
    }
}

/// Whether `expression` reads columns, all of them from `child`.
fn reads_only(expression: &Expression, child: &LogicalOperator) -> bool {
    let bindings = child.column_bindings();
    let mut found = false;
    let mut valid = true;
    for_each_column(expression, &mut |column| {
        found = true;
        valid = valid && local_binding(column).is_some_and(|binding| bindings.contains(&binding));
    });
    found && valid
}

/// Rewrites `expression` in terms of the columns `projection` reads. Fails if the projection
/// computes one of them.
fn rewrite_through_projection(
    expression: &mut Expression,
    projection: &LogicalOperator,
    table_index: u64,
) -> bool {
    if matches!(expression.kind, ExpressionKind::ColumnRef(_)) {
        let source = local_binding(expression)
            .filter(|binding| binding.table_index == table_index)
            .and_then(|binding| projection.expressions.get(binding.column_index as usize))
            .filter(|source| source.return_type == expression.return_type)
            .and_then(local_binding);
        if let (Some(source), ExpressionKind::ColumnRef(column)) = (source, &mut expression.kind) {
            column.binding = source;
            return true;
        }
        return false;
    }
    let mut valid = true;
    expression.for_each_child_mut(|child| {
        valid = valid && rewrite_through_projection(child, projection, table_index);
    });
    valid
}

fn find_placement(
    projection: &LogicalOperator,
    expression_index: usize,
    statistics: &Statistics,
    readers: &HashMap<ColumnBinding, usize>,
) -> Option<Placement> {
    struct Candidate {
        path: Vec<usize>,
        expression: Expression,
        /// Rows below the join.
        cardinality: f64,
        /// Rows of this and all higher joins.
        transported: f64,
        /// Rows of the higher joins that no longer carry the inputs.
        saved: f64,
    }

    let source_cardinality = projection.children[0].estimated_cardinality? as f64;
    let expression = &projection.expressions[expression_index];
    let evaluation = evaluation(expression, statistics, readers)?;
    let output = ColumnBinding::new(projection_index(projection)?, expression_index as u64);
    let output_width = column_width(output, &expression.return_type, statistics)?;
    let evaluation_width = evaluation.input_width + output_width + evaluation.cost;
    let evaluation_cost = source_cardinality * evaluation_width;
    if evaluation_cost == 0.0 {
        return None;
    }

    let mut expression = expression.clone();
    let mut op = &projection.children[0];
    let mut path = Vec::new();
    let mut candidates = Vec::new();
    let (mut transported, mut saved) = (0.0, 0.0);
    // Beyond the first join, a condition or another expression can still need the inputs.
    let mut inputs_end_here = true;
    loop {
        if op.operator_type() == LogicalOperatorType::LogicalFilter {
            if !reads_only(&expression, op) {
                break;
            }
            inputs_end_here = false;
            path.push(0);
            op = &op.children[0];
            continue;
        }
        if let Some(table_index) = projection_index(op) {
            if !rewrite_through_projection(&mut expression, op, table_index) {
                break;
            }
            path.push(0);
            op = &op.children[0];
            continue;
        }
        if !is_inner_join(op) {
            break;
        }
        let Some(join_cardinality) = op.estimated_cardinality else {
            break;
        };
        let child_index = match (
            reads_only(&expression, &op.children[0]),
            reads_only(&expression, &op.children[1]),
        ) {
            (true, false) => 0,
            (false, true) => 1,
            _ => break,
        };
        let child = &op.children[child_index];
        let Some(child_cardinality) = child.estimated_cardinality else {
            break;
        };
        path.push(child_index);
        transported += join_cardinality as f64;
        if inputs_end_here && !reads_any(op, &read_bindings(&expression)) {
            saved += join_cardinality as f64;
        }
        inputs_end_here = false;
        candidates.push(Candidate {
            path: path.clone(),
            expression: expression.clone(),
            cardinality: child_cardinality as f64,
            transported,
            saved,
        });
        op = child;
    }

    let mut best_cost = (evaluation_cost + saved * evaluation.exclusive_input_width) * MINIMUM_COST_RATIO;
    let mut best = None;
    for candidate in candidates {
        let candidate_cost = candidate.cardinality * evaluation_width
            + candidate.transported * output_width
            + (saved - candidate.saved) * evaluation.exclusive_input_width;
        if candidate_cost < best_cost {
            best_cost = candidate_cost;
            best = Some(candidate);
        }
    }
    best.map(|candidate| Placement {
        expression_index,
        path: candidate.path,
        expression: candidate.expression,
    })
}

/// Computes the expressions of `group`, which share their new place, in a projection there.
fn apply_placements(
    optimizer: &Optimizer,
    statistics: &mut Statistics,
    upper: &mut LogicalOperator,
    group: Vec<Placement>,
) -> Result<()> {
    let Some(upper_index) = projection_index(upper) else {
        return Err(Error::internal("Projection placement outside a projection"));
    };
    let path = group[0].path.clone();
    let old_upper_bindings = upper.children[0].column_bindings();
    let old_child_bindings: Vec<Vec<ColumnBinding>> = (1..=path.len())
        .map(|length| node(&upper.children[0], &path[..length]).column_bindings())
        .collect();

    let target = node_mut(&mut upper.children[0], &path);
    target.resolve_operator_types()?;
    let old_bindings = target.column_bindings();
    let lower_index = optimizer.generate_table_index();
    let lower_binding = |index: usize| ColumnBinding::new(lower_index, index as u64);
    let mut expressions: Vec<Expression> = old_bindings
        .iter()
        .zip(&target.types)
        .map(|(&binding, ty)| Expression::column_ref("", ty.clone(), binding, 0))
        .collect();
    let mut computed = Vec::with_capacity(group.len());
    for placement in group {
        let output = ColumnBinding::new(upper_index, placement.expression_index as u64);
        let binding = lower_binding(expressions.len());
        copy_statistics(statistics, output, binding);
        computed.push((
            placement.expression_index,
            placement.expression.return_type.clone(),
            binding,
        ));
        expressions.push(placement.expression);
    }
    let cardinality = target.estimated_cardinality;
    let child = std::mem::replace(
        target,
        LogicalOperator::new(LogicalKind::DummyScan { table_index: 0 }),
    );
    let mut lower = LogicalOperator::projection(lower_index, expressions, child);
    lower.estimated_cardinality = cardinality;
    *target = lower;

    let mut replacements = BindingReplacementGraph::default();
    for (index, &old) in old_bindings.iter().enumerate() {
        replacements.add(old, lower_binding(index))?;
        copy_statistics(statistics, old, lower_binding(index));
    }

    // Pass the results on to the projection above.
    for (depth, old_child_bindings) in old_child_bindings.into_iter().enumerate().rev() {
        let step = node_mut(&mut upper.children[0], &path[..depth]);
        ColumnBindingRewrite::apply_to_child(step, path[depth], old_child_bindings, &replacements, None)?;
        if let Some(table_index) = projection_index(step) {
            for (_, ty, binding) in &mut computed {
                step.expressions
                    .push(Expression::column_ref("", ty.clone(), *binding, 0));
                let output = ColumnBinding::new(table_index, step.expressions.len() as u64 - 1);
                copy_statistics(statistics, *binding, output);
                *binding = output;
            }
        } else {
            for (_, _, binding) in &computed {
                expose_binding(step, path[depth], *binding)?;
            }
        }
    }
    ColumnBindingRewrite::apply_to_operator_bindings(upper, &replacements, None)?;
    ColumnBindingRewrite::validate_output(
        &old_upper_bindings,
        &upper.children[0].column_bindings(),
        &replacements,
    )?;
    for (index, ty, binding) in computed {
        let alias = std::mem::take(&mut upper.expressions[index].alias);
        upper.expressions[index] = Expression::column_ref(alias, ty, binding, 0);
    }
    Ok(())
}
