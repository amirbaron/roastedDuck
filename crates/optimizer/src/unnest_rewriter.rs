//! Removing the decorrelation of a lateral UNNEST (DuckDB 2.0.1's
//! `optimizer/unnest_rewriter.cpp`): a correlated `UNNEST` of the outer rows' lists is
//! decorrelated into a delim join numbering the outer rows, or, with `delim_join_as_cte`,
//! into a join of the outer rows' CTE with an UNNEST of its deduplicated domain. The
//! UNNEST can instead run directly on the outer rows, carrying their columns.
//!
//! Operators are addressed by their child-index path from the root, as the plan is owned.

use std::collections::HashMap;

use roastedduck_ast::{CteMaterialize, JoinType};
use roastedduck_common::{Error, Result};
use roastedduck_planner::expression::BoundUnnestExpression;
use roastedduck_planner::expression_binder::is_unnest_function;
use roastedduck_planner::function_binder::add_cast_to_type;
use roastedduck_planner::{
    ClientContext, ColumnBinding, Expression, ExpressionKind, ExpressionType, LogicalKind, LogicalOperator,
    LogicalOperatorType,
};
use roastedduck_types::{LogicalType, LogicalTypeId};

use crate::column_binding_replacer::{ColumnBindingReplacer, ReplacementBinding};

/// A column of the delim join's input (DuckDB's `LHSBinding`).
struct LhsBinding {
    binding: ColumnBinding,
    ty: LogicalType,
    alias: roastedduck_common::ByteString,
}

/// Rewrites the bindings of column references, each by the first matching replacement
/// (DuckDB's `UnnestRewriterPlanUpdater`).
#[derive(Default)]
struct PlanUpdater {
    replace_bindings: Vec<(ColumnBinding, ColumnBinding)>,
}

impl PlanUpdater {
    fn visit_operator(&self, op: &mut LogicalOperator) {
        roastedduck_common::stack::grow(|| {
            for child in &mut op.children {
                self.visit_operator(child);
            }
        });
        op.for_each_expression_mut(|expression| self.visit_expression(expression));
    }

    fn visit_expression(&self, expression: &mut Expression) {
        if let ExpressionKind::ColumnRef(column) = &mut expression.kind
            && let Some((_, new)) = self
                .replace_bindings
                .iter()
                .find(|(old, _)| *old == column.binding)
        {
            column.binding = *new;
        }
        roastedduck_common::stack::grow(|| {
            expression.for_each_child_mut(|child| self.visit_expression(child));
        });
    }
}

/// DuckDB's `UnnestRewriter`.
struct UnnestRewriter<'a> {
    context: &'a ClientContext,
    delim_columns: Vec<ColumnBinding>,
    lhs_bindings: Vec<LhsBinding>,
    overwritten_table_index: u64,
    distinct_unnest_count: usize,
}

fn missing() -> Error {
    Error::internal("UnnestRewriter: unexpected plan shape")
}

fn at<'a>(root: &'a LogicalOperator, path: &[usize]) -> Result<&'a LogicalOperator> {
    let mut node = root;
    for &index in path {
        node = node.children.get(index).ok_or_else(missing)?;
    }
    Ok(node)
}

fn at_mut<'a>(root: &'a mut LogicalOperator, path: &[usize]) -> Result<&'a mut LogicalOperator> {
    let mut node = root;
    for &index in path {
        node = node.children.get_mut(index).ok_or_else(missing)?;
    }
    Ok(node)
}

fn child_path(path: &[usize], child_index: usize) -> Vec<usize> {
    let mut result = path.to_vec();
    result.push(child_index);
    result
}

/// An operator moved out of `op` (DuckDB moves the `unique_ptr`).
fn take(op: &mut LogicalOperator) -> LogicalOperator {
    std::mem::replace(op, LogicalOperator::new(LogicalKind::CrossProduct))
}

/// DuckDB's `IsSupportedUnnestTop`.
fn is_supported_unnest_top(op_type: LogicalOperatorType) -> bool {
    matches!(
        op_type,
        LogicalOperatorType::LogicalProjection
            | LogicalOperatorType::LogicalWindow
            | LogicalOperatorType::LogicalFilter
            | LogicalOperatorType::LogicalAggregateAndGroupBy
            | LogicalOperatorType::LogicalUnnest
    )
}

/// DuckDB's `FindBindingIndex`.
fn find_binding_index(bindings: &[ColumnBinding], binding: ColumnBinding) -> Option<usize> {
    bindings.iter().position(|candidate| *candidate == binding)
}

/// DuckDB's `CountUniqueBindings`.
fn count_unique_bindings(bindings: &[ColumnBinding]) -> usize {
    let mut unique: Vec<ColumnBinding> = Vec::new();
    for binding in bindings {
        if !unique.contains(binding) {
            unique.push(*binding);
        }
    }
    unique.len()
}

/// DuckDB's `CountCTERefs`.
fn count_cte_refs(op: &LogicalOperator, cte_index: u64) -> usize {
    let own = usize::from(is_cte_ref(op, cte_index));
    own + roastedduck_common::stack::grow(|| {
        op.children
            .iter()
            .map(|child| count_cte_refs(child, cte_index))
            .sum::<usize>()
    })
}

/// DuckDB's `IsCTERef`.
fn is_cte_ref(op: &LogicalOperator, cte_index: u64) -> bool {
    matches!(&op.kind, LogicalKind::CteRef { cte_index: index, .. } if *index == cte_index)
}

/// The side of `join` that references CTE `cte_index` (DuckDB's `FindCTERefSide`).
fn find_cte_ref_side(join: &LogicalOperator, cte_index: u64) -> Option<usize> {
    (0..2).find(|&side| {
        join.children
            .get(side)
            .is_some_and(|child| is_cte_ref(child, cte_index))
    })
}

/// The positions of the delim side and the other side of a delim join.
fn delim_sides(delim_join: &LogicalOperator) -> (usize, usize) {
    let flipped = matches!(&delim_join.kind, LogicalKind::ComparisonJoin(join) if join.delim_flipped);
    let delim_index = usize::from(flipped);
    (delim_index, 1 - delim_index)
}

/// The child positions leading from `op` to the operator with node id `id`.
fn find_path(op: &LogicalOperator, id: u64) -> Option<Vec<usize>> {
    if op.node_id() == id {
        return Some(Vec::new());
    }
    op.children.iter().enumerate().find_map(|(index, child)| {
        find_path(child, id).map(|mut path| {
            path.insert(0, index);
            path
        })
    })
}

/// The argument of an UNNEST as a list (DuckDB's `BoundCastExpression::AddArrayCastToList`).
fn add_array_cast_to_list(context: &ClientContext, expression: Expression) -> Result<Expression> {
    if expression.return_type.id() != LogicalTypeId::Array {
        return Ok(expression);
    }
    let Some((element, _)) = expression.return_type.array_child() else {
        return Ok(expression);
    };
    let list = LogicalType::list(element.clone());
    add_cast_to_type(context, expression, &list, false)
}

/// Turns the `unnest` table function at `slot` (over a projection) into an UNNEST operator
/// below the projection: the projection's references to the function's columns read the
/// UNNEST's instead (the shared body of DuckDB's pattern 2 conversion in `FindCandidates`
/// and `ConvertCTETableInOutUnnest`). Returns false, changing nothing, when an argument is
/// not a plain column.
fn convert_table_in_out_unnest(
    context: &ClientContext,
    root: &mut LogicalOperator,
    slot_path: &[usize],
) -> Result<bool> {
    let slot = at_mut(root, slot_path)?;
    let unnest_get_columns = slot.column_bindings();
    let LogicalKind::Get(get) = &slot.kind else {
        return Err(missing());
    };
    let unnest_get_index = get.table_index;
    slot.resolve_operator_types()?;
    {
        let projection = slot.children.first().ok_or_else(missing)?;
        for binding in &unnest_get_columns {
            if binding.table_index != unnest_get_index {
                // not part of the unnest
                continue;
            }
            let expression = projection
                .expressions
                .get(binding.column_index as usize)
                .ok_or_else(|| Error::internal("LogicalProjection::GetExpression - table index mismatch"))?;
            if !matches!(expression.kind, ExpressionKind::ColumnRef(_)) {
                // unnest reference is not a projection reference - bail
                return Ok(false);
            }
        }
    }

    // perform the actual rewrite
    let mut unnest_get = take(slot);
    let mut projection = unnest_get.children.swap_remove(0);
    let LogicalKind::Projection {
        table_index: projection_index,
    } = projection.kind
    else {
        return Err(missing());
    };
    let input = take(projection.children.first_mut().ok_or_else(missing)?);
    let mut unnest = LogicalOperator::new(LogicalKind::Unnest {
        unnest_index: unnest_get_index,
    });
    unnest.children.push(input);
    let mut replacer = ColumnBindingReplacer::default();
    for (i, binding) in unnest_get_columns.iter().enumerate() {
        if binding.table_index != unnest_get_index {
            // not part of the unnest
            continue;
        }
        let ty = unnest_get.types.get(i).cloned().ok_or_else(missing)?;
        let column = binding.column_index as usize;
        let argument = &projection.expressions[column];
        let ExpressionKind::ColumnRef(argument_ref) = &argument.kind else {
            return Err(missing());
        };
        let alias = argument.alias.clone();
        let depth = argument_ref.depth;
        let child = add_array_cast_to_list(context, argument.copy())?;
        let unnest_expression = Expression::new(
            ExpressionType::BoundUnnest,
            ty.clone(),
            ExpressionKind::Unnest(Box::new(BoundUnnestExpression { child })),
        );
        unnest.expressions.push(unnest_expression);
        let unnest_column = ColumnBinding::new(unnest_get_index, unnest.expressions.len() as u64 - 1);
        projection.expressions[column] = Expression::column_ref(alias, ty.clone(), unnest_column, depth);
        if let Some(projection_type) = projection.types.get_mut(column) {
            *projection_type = ty.clone();
        }
        replacer.replacement_bindings.push(ReplacementBinding::with_type(
            *binding,
            ColumnBinding::new(projection_index, binding.column_index),
            ty,
        ));
    }
    projection.children[0] = unnest;
    let stop_operator = projection.node_id();
    *at_mut(root, slot_path)? = projection;
    replacer.visit_operator_until(root, Some(stop_operator));
    Ok(true)
}

/// The operators whose child is a delim join of a numbered input (a window) with an
/// UNNEST of the delim scan under projections, bottom-up (DuckDB's `FindCandidates`).
/// The `unnest` table function over a projection of the delim scan is turned into that
/// shape first.
fn find_candidates(
    context: &ClientContext,
    root: &mut LogicalOperator,
    path: &mut Vec<usize>,
    candidates: &mut Vec<u64>,
) -> Result<()> {
    // search children before adding, so that we add candidates bottom-up
    let child_count = at(root, path)?.children.len();
    for index in 0..child_count {
        path.push(index);
        roastedduck_common::stack::grow(|| find_candidates(context, root, path, candidates))?;
        path.pop();
    }

    // search for operator that has a LOGICAL_DELIM_JOIN as its child
    let op = at(root, path)?;
    let node_id = op.node_id();
    let [delim_join] = op.children.as_slice() else {
        return Ok(());
    };
    if delim_join.operator_type() != LogicalOperatorType::LogicalDelimJoin {
        return Ok(());
    }
    let LogicalKind::ComparisonJoin(join) = &delim_join.kind else {
        return Ok(());
    };
    // only support INNER delim joins with exactly one condition
    if join.join_type != JoinType::Inner || join.conditions.len() != 1 {
        return Ok(());
    }
    // LHS child is a window
    let (delim_index, other_index) = delim_sides(delim_join);
    if delim_join.children[delim_index].operator_type() != LogicalOperatorType::LogicalWindow {
        return Ok(());
    }
    // RHS child must be projection(s) followed by an UNNEST
    let other = &delim_join.children[other_index];
    let mut current = other;
    while current.operator_type() == LogicalOperatorType::LogicalProjection {
        let [child] = current.children.as_slice() else {
            break;
        };
        current = child;
    }
    // pattern1: delim_get -> unnest-> projection
    if current.operator_type() == LogicalOperatorType::LogicalUnnest
        && current.children.first().map(LogicalOperator::operator_type)
            == Some(LogicalOperatorType::LogicalDelimGet)
    {
        candidates.push(node_id);
        return Ok(());
    }
    let LogicalKind::Get(get) = &other.kind else {
        return Ok(());
    };
    if !is_unnest_function(get.function.name.as_bytes()) {
        return Ok(());
    }
    // pattern2: delim_get -> projection -> table_in_out(unnest)
    if get.ordinality_index.is_some() {
        // we also unnest delim_index so cannot rewrite it
        return Ok(());
    }
    let Some(projection) = other.children.first() else {
        return Ok(());
    };
    // find pattern2 and convert to pattern1
    if projection.operator_type() != LogicalOperatorType::LogicalProjection
        || projection.children.first().map(LogicalOperator::operator_type)
            != Some(LogicalOperatorType::LogicalDelimGet)
    {
        return Ok(());
    }
    let slot_path = [path.as_slice(), &[0, other_index]].concat();
    if convert_table_in_out_unnest(context, root, &slot_path)? {
        candidates.push(node_id);
    }
    Ok(())
}

/// DuckDB's `ConvertCTETableInOutUnnest`: the `unnest` table function at `slot_path` over
/// a projection of a reference to `input_cte_index` (any input if not
/// `require_input_cte_ref`) becomes an UNNEST operator.
fn convert_cte_table_in_out_unnest(
    context: &ClientContext,
    root: &mut LogicalOperator,
    slot_path: &[usize],
    input_cte_index: u64,
    require_input_cte_ref: bool,
) -> Result<bool> {
    let op = at(root, slot_path)?;
    let LogicalKind::Get(get) = &op.kind else {
        return Ok(false);
    };
    if !is_unnest_function(get.function.name.as_bytes()) || get.ordinality_index.is_some() {
        return Ok(false);
    }
    let [projection] = op.children.as_slice() else {
        return Ok(false);
    };
    if projection.operator_type() != LogicalOperatorType::LogicalProjection {
        return Ok(false);
    }
    let [input] = projection.children.as_slice() else {
        return Ok(false);
    };
    if require_input_cte_ref && !is_cte_ref(input, input_cte_index) {
        return Ok(false);
    }
    convert_table_in_out_unnest(context, root, slot_path)
}

/// Traces the bindings `dedup_op` emits back through projections and the aggregate groups
/// to the delimiter columns of the domain CTE's producer, when an earlier CTE inlining pass
/// removed the explicit dedup CTE (DuckDB's `GetInlineDedupColumns`).
fn get_inline_dedup_columns(
    domain_table_index: u64,
    domain_definition: &LogicalOperator,
    dedup_op: &LogicalOperator,
    dedup_columns: &mut Vec<ColumnBinding>,
) -> bool {
    let source_bindings = domain_definition.column_bindings();
    let mut traced_bindings = dedup_op.column_bindings();
    let mut current = dedup_op;
    while let LogicalKind::Projection { .. } = current.kind {
        let [child] = current.children.as_slice() else {
            return false;
        };
        let current_bindings = current.column_bindings();
        for binding in &mut traced_bindings {
            let Some(binding_index) = find_binding_index(&current_bindings, *binding) else {
                continue;
            };
            let Some(expression) = current.expressions.get(binding_index) else {
                return false;
            };
            let ExpressionKind::ColumnRef(column) = &expression.kind else {
                return false;
            };
            if column.depth != 0 {
                return false;
            }
            *binding = column.binding;
        }
        current = child;
    }
    let LogicalKind::Aggregate(aggregate) = &current.kind else {
        return false;
    };
    let [aggregate_child] = current.children.as_slice() else {
        return false;
    };
    if !is_cte_ref(aggregate_child, domain_table_index) {
        return false;
    }
    let aggregate_bindings = current.column_bindings();
    let aggregate_child_bindings = aggregate_child.column_bindings();
    for binding in &traced_bindings {
        let source_index = match find_binding_index(&aggregate_bindings, *binding) {
            None => find_binding_index(&aggregate_child_bindings, *binding),
            Some(aggregate_index) => {
                let Some(group) = aggregate.groups.get(aggregate_index) else {
                    return false;
                };
                let ExpressionKind::ColumnRef(column) = &group.kind else {
                    return false;
                };
                if column.depth != 0 {
                    return false;
                }
                find_binding_index(&aggregate_child_bindings, column.binding)
            }
        };
        let Some(source_index) = source_index.filter(|&index| index < source_bindings.len()) else {
            return false;
        };
        dedup_columns.push(source_bindings[source_index]);
    }
    !dedup_columns.is_empty()
}

impl<'a> UnnestRewriter<'a> {
    fn new(context: &'a ClientContext) -> Self {
        Self {
            context,
            delim_columns: Vec::new(),
            lhs_bindings: Vec::new(),
            overwritten_table_index: 0,
            distinct_unnest_count: 0,
        }
    }

    fn clear(&mut self) {
        self.delim_columns.clear();
        self.lhs_bindings.clear();
    }

    /// DuckDB's `UnnestRewriter::Optimize`.
    fn optimize(&mut self, plan: &mut LogicalOperator) -> Result<()> {
        let mut updater = PlanUpdater::default();
        let mut candidates = Vec::new();
        find_candidates(self.context, plan, &mut Vec::new(), &mut candidates)?;
        // rewrite the plan and update the bindings
        for candidate in candidates {
            let Some(path) = find_path(plan, candidate) else {
                continue;
            };
            // rearrange the logical operators
            if self.rewrite_candidate(at_mut(plan, &path)?)? {
                // update the bindings of the BOUND_UNNEST expression
                self.update_bound_unnest_bindings(&mut updater, at_mut(plan, &path)?)?;
                // update the sequence of LOGICAL_PROJECTION(s)
                self.update_rhs_bindings(plan, &path, &mut updater)?;
                // reset
                self.clear();
            }
        }
        self.rewrite_cte_candidates(plan, &mut Vec::new(), &mut updater)?;
        Ok(())
    }

    /// DuckDB's `RewriteCTECandidates`, bottom-up.
    fn rewrite_cte_candidates(
        &mut self,
        root: &mut LogicalOperator,
        path: &mut Vec<usize>,
        updater: &mut PlanUpdater,
    ) -> Result<bool> {
        let mut changed = false;
        let child_count = at(root, path)?.children.len();
        for index in 0..child_count {
            path.push(index);
            changed = roastedduck_common::stack::grow(|| self.rewrite_cte_candidates(root, path, updater))?
                || changed;
            path.pop();
        }
        Ok(self.rewrite_cte_candidate(root, path, updater)? || changed)
    }

    /// The materialized CTE at `path`, its table index, if it is a default one with two
    /// children.
    fn default_cte(op: &LogicalOperator) -> Option<u64> {
        match &op.kind {
            LogicalKind::MaterializedCte {
                table_index,
                materialize: CteMaterialize::CteMaterializeDefault,
                ..
            } if op.children.len() == 2 => Some(*table_index),
            _ => None,
        }
    }

    /// DuckDB's `RewriteInlineCTEDedupCandidate`: the domain CTE at `path` whose dedup CTE
    /// was inlined.
    fn rewrite_inline_cte_dedup_candidate(
        &mut self,
        root: &mut LogicalOperator,
        path: &[usize],
        updater: &mut PlanUpdater,
    ) -> Result<bool> {
        let candidate = at(root, path)?;
        let Some(domain_table_index) = Self::default_cte(candidate) else {
            return Ok(false);
        };
        if count_cte_refs(candidate, domain_table_index) != 2 {
            return Ok(false);
        }
        // The topmost operator: below projections whose child is not a comparison join.
        let mut topmost_depth = 0;
        let mut topmost = &candidate.children[1];
        while topmost.operator_type() == LogicalOperatorType::LogicalProjection
            && topmost.children.len() == 1
            && topmost.children[0].operator_type() != LogicalOperatorType::LogicalComparisonJoin
        {
            topmost = &topmost.children[0];
            topmost_depth += 1;
        }
        if !is_supported_unnest_top(topmost.operator_type())
            || topmost.children.len() != 1
            || topmost.children[0].operator_type() != LogicalOperatorType::LogicalComparisonJoin
        {
            return Ok(false);
        }
        let join_op = &topmost.children[0];
        let LogicalKind::ComparisonJoin(join) = &join_op.kind else {
            return Ok(false);
        };
        if join.join_type != JoinType::Inner || join.conditions.len() != 1 || join_op.children.len() != 2 {
            return Ok(false);
        }
        let Some(domain_side) = find_cte_ref_side(join_op, domain_table_index) else {
            return Ok(false);
        };
        let other_side = 1 - domain_side;
        let domain_ref_bindings = join_op.children[domain_side].column_bindings();
        let topmost_path: Vec<usize> = [path, &[1], &vec![0; topmost_depth]].concat();
        let join_path = child_path(&topmost_path, 0);
        let other_path = child_path(&join_path, other_side);
        if at(root, &other_path)?.operator_type() == LogicalOperatorType::LogicalGet
            && !convert_cte_table_in_out_unnest(self.context, root, &other_path, domain_table_index, false)?
        {
            return Ok(false);
        }

        // The path down to the UNNEST.
        let mut unnest_path = other_path.clone();
        let mut path_to_unnest = 0;
        loop {
            let current = at(root, &unnest_path)?;
            if current.operator_type() != LogicalOperatorType::LogicalProjection {
                break;
            }
            if current.children.len() != 1 {
                return Ok(false);
            }
            unnest_path.push(0);
            path_to_unnest += 1;
        }
        let unnest = at(root, &unnest_path)?;
        if unnest.operator_type() != LogicalOperatorType::LogicalUnnest || unnest.children.len() != 1 {
            return Ok(false);
        }

        {
            let candidate_op = at_mut(root, path)?;
            candidate_op.children[0].resolve_operator_types()?;
        }
        let candidate = at(root, path)?;
        let unnest = at(root, &unnest_path)?;
        let mut candidate_delim_columns = Vec::new();
        if !get_inline_dedup_columns(
            domain_table_index,
            &candidate.children[0],
            &unnest.children[0],
            &mut candidate_delim_columns,
        ) {
            return Ok(false);
        }
        let dedup_bindings = unnest.children[0].column_bindings();
        if dedup_bindings.len() != candidate_delim_columns.len() {
            return Ok(false);
        }

        self.delim_columns = candidate_delim_columns;
        self.get_lhs_expressions(&mut at_mut(root, path)?.children[0])?;
        if domain_ref_bindings.len() != self.lhs_bindings.len() {
            self.clear();
            return Ok(false);
        }

        // After replacing the CTE refs by the shared domain producer, expressions in the
        // continuation must read directly from the producer bindings. Projection pullup can
        // leave projections above a pushed filter/join; those still reference the domain CTE
        // scan and must be rewritten with the join subtree. The dedup bindings are retargeted
        // to their original delimiter columns.
        let mut domain_ref_replacer = ColumnBindingReplacer::default();
        for (binding, lhs) in domain_ref_bindings.iter().zip(&self.lhs_bindings) {
            domain_ref_replacer
                .replacement_bindings
                .push(ReplacementBinding::with_type(
                    *binding,
                    lhs.binding,
                    lhs.ty.clone(),
                ));
        }
        for (binding, delim_column) in dedup_bindings.iter().zip(&self.delim_columns) {
            domain_ref_replacer
                .replacement_bindings
                .push(ReplacementBinding::new(*binding, *delim_column));
        }
        domain_ref_replacer.visit_operator(&mut at_mut(root, path)?.children[1]);
        self.overwritten_table_index = dedup_bindings[0].table_index;
        // Inline CTE dedup inputs can contain repeated source columns, e.g. table-in-out
        // UNNEST can project an input column and carry it again as a delimiter column. The
        // RHS projection path only has the unique delimiter columns at its tail.
        self.distinct_unnest_count = count_unique_bindings(&self.delim_columns);

        let domain_definition = take(&mut at_mut(root, path)?.children[0]);
        at_mut(root, &unnest_path)?.children[0] = domain_definition;
        if path_to_unnest == 0 {
            updater.replace_bindings = dedup_bindings
                .iter()
                .copied()
                .zip(self.delim_columns.iter().copied())
                .collect();
            for expression in &mut at_mut(root, &unnest_path)?.expressions {
                updater.visit_expression(expression);
            }
            updater.replace_bindings.clear();
            let unnest = take(at_mut(root, &unnest_path)?);
            at_mut(root, &topmost_path)?.children[0] = unnest;
            let candidate_op = at_mut(root, path)?;
            let query = take(&mut candidate_op.children[1]);
            *candidate_op = query;
            self.clear();
            return Ok(true);
        }
        let top_projection = take(at_mut(root, &other_path)?);
        at_mut(root, &topmost_path)?.children[0] = top_projection;
        let candidate_op = at_mut(root, path)?;
        let query = take(&mut candidate_op.children[1]);
        *candidate_op = query;
        let rewritten_topmost_path: Vec<usize> = [path, &vec![0; topmost_depth]].concat();
        self.update_bound_unnest_bindings(updater, at_mut(root, &rewritten_topmost_path)?)?;
        self.update_rhs_bindings(root, &rewritten_topmost_path, updater)?;
        self.clear();
        Ok(true)
    }

    /// DuckDB's `RewriteCTECandidate`: a domain CTE over a dedup CTE whose query joins the
    /// domain with an UNNEST of the dedup CTE.
    fn rewrite_cte_candidate(
        &mut self,
        root: &mut LogicalOperator,
        path: &[usize],
        updater: &mut PlanUpdater,
    ) -> Result<bool> {
        let Some(domain_table_index) = Self::default_cte(at(root, path)?) else {
            return Ok(false);
        };
        if self.rewrite_inline_cte_dedup_candidate(root, path, updater)? {
            return Ok(true);
        }
        let candidate = at(root, path)?;
        let outer_projection = &candidate.children[1];
        if outer_projection.operator_type() != LogicalOperatorType::LogicalProjection
            || outer_projection.children.len() != 1
        {
            return Ok(false);
        }
        let dedup_cte = &outer_projection.children[0];
        let Some(dedup_table_index) = Self::default_cte(dedup_cte) else {
            return Ok(false);
        };
        let LogicalKind::MaterializedCte { column_count, .. } = &dedup_cte.kind else {
            return Ok(false);
        };
        let dedup_column_count = *column_count as usize;
        let dedup_op = &dedup_cte.children[0];
        if dedup_op.operator_type() != LogicalOperatorType::LogicalAggregateAndGroupBy {
            return Ok(false);
        }
        let [dedup_child] = dedup_op.children.as_slice() else {
            return Ok(false);
        };
        if !is_cte_ref(dedup_child, domain_table_index) {
            return Ok(false);
        }
        {
            let candidate_op = at_mut(root, path)?;
            candidate_op.children[0].resolve_operator_types()?;
        }
        let candidate = at(root, path)?;
        let dedup_cte = &candidate.children[1].children[0];
        let dedup_op = &dedup_cte.children[0];
        let LogicalKind::Aggregate(dedup) = &dedup_op.kind else {
            return Ok(false);
        };
        let source_bindings = candidate.children[0].column_bindings();
        let dedup_child_bindings = dedup_op.children[0].column_bindings();
        let mut candidate_delim_columns = Vec::with_capacity(dedup.groups.len());
        for group in &dedup.groups {
            let ExpressionKind::ColumnRef(column) = &group.kind else {
                return Ok(false);
            };
            if column.depth != 0 {
                return Ok(false);
            }
            let Some(source_index) = find_binding_index(&dedup_child_bindings, column.binding)
                .filter(|&index| index < source_bindings.len())
            else {
                return Ok(false);
            };
            candidate_delim_columns.push(source_bindings[source_index]);
        }
        if candidate_delim_columns.is_empty() || candidate_delim_columns.len() != dedup_column_count {
            return Ok(false);
        }
        if count_cte_refs(candidate, domain_table_index) != 2
            || count_cte_refs(candidate, dedup_table_index) != 1
        {
            return Ok(false);
        }
        let topmost = &dedup_cte.children[1];
        if !is_supported_unnest_top(topmost.operator_type())
            || topmost.children.len() != 1
            || topmost.children[0].operator_type() != LogicalOperatorType::LogicalComparisonJoin
        {
            return Ok(false);
        }
        let join_op = &topmost.children[0];
        let LogicalKind::ComparisonJoin(join) = &join_op.kind else {
            return Ok(false);
        };
        if join.join_type != JoinType::Inner || join.conditions.len() != 1 || join_op.children.len() != 2 {
            return Ok(false);
        }
        let Some(domain_side) = find_cte_ref_side(join_op, domain_table_index) else {
            return Ok(false);
        };
        let other_side = 1 - domain_side;
        let topmost_path: Vec<usize> = [path, &[1, 0, 1]].concat();
        let join_path = child_path(&topmost_path, 0);
        let other_path = child_path(&join_path, other_side);
        if at(root, &other_path)?.operator_type() == LogicalOperatorType::LogicalGet
            && !convert_cte_table_in_out_unnest(self.context, root, &other_path, dedup_table_index, true)?
        {
            return Ok(false);
        }

        let mut unnest_path = other_path.clone();
        let mut path_to_unnest = 0;
        loop {
            let current = at(root, &unnest_path)?;
            if current.operator_type() != LogicalOperatorType::LogicalProjection {
                break;
            }
            if current.children.len() != 1 {
                return Ok(false);
            }
            unnest_path.push(0);
            path_to_unnest += 1;
        }
        let unnest = at(root, &unnest_path)?;
        if path_to_unnest == 0 || unnest.operator_type() != LogicalOperatorType::LogicalUnnest {
            return Ok(false);
        }
        let [dedup_ref] = unnest.children.as_slice() else {
            return Ok(false);
        };
        let LogicalKind::CteRef {
            table_index: dedup_ref_table_index,
            cte_index,
            chunk_types,
            ..
        } = &dedup_ref.kind
        else {
            return Ok(false);
        };
        if *cte_index != dedup_table_index || chunk_types.len() != candidate_delim_columns.len() {
            return Ok(false);
        }
        let dedup_ref_table_index = *dedup_ref_table_index;
        let dedup_ref_column_count = chunk_types.len();

        self.delim_columns = candidate_delim_columns;
        self.get_lhs_expressions(&mut at_mut(root, path)?.children[0])?;
        self.overwritten_table_index = dedup_ref_table_index;
        self.distinct_unnest_count = dedup_ref_column_count;

        let domain_definition = take(&mut at_mut(root, path)?.children[0]);
        at_mut(root, &unnest_path)?.children[0] = domain_definition;
        let top_projection = take(at_mut(root, &other_path)?);
        at_mut(root, &topmost_path)?.children[0] = top_projection;

        self.update_bound_unnest_bindings(updater, at_mut(root, &topmost_path)?)?;
        self.update_rhs_bindings(root, &topmost_path, updater)?;

        // The domain CTE gives way to its outer projection, whose dedup CTE gives way to its
        // query.
        let candidate_op = at_mut(root, path)?;
        let mut replacement = take(&mut candidate_op.children[1]);
        let mut dedup_cte = take(&mut replacement.children[0]);
        replacement.children[0] = take(&mut dedup_cte.children[1]);
        *candidate_op = replacement;
        self.clear();
        Ok(true)
    }

    /// DuckDB's `RewriteCandidate`: the UNNEST reads the numbered input directly and the
    /// delim join is replaced by its other side.
    fn rewrite_candidate(&mut self, topmost: &mut LogicalOperator) -> Result<bool> {
        if !is_supported_unnest_top(topmost.operator_type()) {
            return Ok(false);
        }
        // get the LOGICAL_DELIM_JOIN, which is a child of the candidate
        let delim_join = topmost.children.first_mut().ok_or_else(missing)?;
        let (delim_index, other_index) = delim_sides(delim_join);
        // DuckDB's `RewriteCandidate` moves the first projection above the UNNEST up; a
        // plan without one is not rewritten.
        if delim_join.children[other_index].operator_type() != LogicalOperatorType::LogicalProjection {
            return Ok(false);
        }
        self.get_delim_columns(delim_join)?;

        // LHS of the LOGICAL_DELIM_JOIN is a LOGICAL_WINDOW that contains a
        // LOGICAL_PROJECTION/LOGICAL_CROSS_JOIN; this lhs_proj later becomes the child of
        // the UNNEST
        let window = delim_join.children.get_mut(delim_index).ok_or_else(missing)?;
        let lhs = window.children.first_mut().ok_or_else(missing)?;
        self.get_lhs_expressions(lhs)?;

        // find the LOGICAL_UNNEST and store the table index of its child
        let mut unnest = &delim_join.children[other_index];
        while unnest.operator_type() == LogicalOperatorType::LogicalProjection {
            unnest = unnest.children.first().ok_or_else(missing)?;
        }
        let LogicalKind::DelimGet {
            table_index,
            chunk_types,
        } = &unnest.children.first().ok_or_else(missing)?.kind
        else {
            return Err(missing());
        };
        self.overwritten_table_index = *table_index;
        self.distinct_unnest_count = chunk_types.len();

        // make the lhs_proj the child of the LOGICAL_UNNEST
        let lhs = take(&mut delim_join.children[delim_index].children[0]);
        let mut unnest = &mut delim_join.children[other_index];
        while unnest.operator_type() == LogicalOperatorType::LogicalProjection {
            unnest = unnest.children.first_mut().ok_or_else(missing)?;
        }
        unnest.children[0] = lhs;

        // replace the LOGICAL_DELIM_JOIN with its RHS child operator
        let other = take(&mut delim_join.children[other_index]);
        topmost.children[0] = other;
        Ok(true)
    }

    /// DuckDB's `UpdateRHSBindings`: the projections above the UNNEST drop the trailing
    /// delimiter columns and carry the input's columns in front instead.
    fn update_rhs_bindings(
        &mut self,
        plan: &mut LogicalOperator,
        path: &[usize],
        updater: &mut PlanUpdater,
    ) -> Result<()> {
        let shift = self.lhs_bindings.len() as u64;
        // The projections on the way to the UNNEST, top first.
        let mut projection_paths = Vec::new();
        {
            let mut current_path = child_path(path, 0);
            while at(plan, &current_path)?.operator_type() == LogicalOperatorType::LogicalProjection {
                projection_paths.push(current_path.clone());
                current_path.push(0);
            }
        }

        // The trailing columns are duplicate-eliminated delimiter columns. References to
        // those slots should point at the prepended LHS columns after the rewrite, not at
        // shifted payload columns. Upper projections in the path reference the trailing
        // slots of the projection below them, so resolve bottom-up through the chain of
        // trailing slots.
        let mut trailing_slot_to_lhs: HashMap<ColumnBinding, usize> = HashMap::new();
        for projection_path in projection_paths.iter().rev() {
            let projection = at(plan, projection_path)?;
            let LogicalKind::Projection { table_index } = projection.kind else {
                return Err(missing());
            };
            if projection.expressions.len() <= self.distinct_unnest_count {
                return Err(missing());
            }
            let payload_count = projection.expressions.len() - self.distinct_unnest_count;
            for i in payload_count..projection.expressions.len() {
                let ExpressionKind::ColumnRef(column) = &projection.expressions[i].kind else {
                    continue;
                };
                let mut removed_binding = column.binding;
                let found_lhs_index = if let Some(&chained) = trailing_slot_to_lhs.get(&removed_binding) {
                    Some(chained)
                } else {
                    if removed_binding.table_index == self.overwritten_table_index
                        && (removed_binding.column_index as usize) < self.delim_columns.len()
                    {
                        // CTE-based rewrites can still reference the deduplicated input here;
                        // translate it back to the corresponding domain producer column before
                        // finding the new LHS projection slot.
                        removed_binding = self.delim_columns[removed_binding.column_index as usize];
                    }
                    self.lhs_bindings
                        .iter()
                        .position(|lhs| lhs.binding == removed_binding)
                };
                if let Some(found_lhs_index) = found_lhs_index {
                    let source_binding = ColumnBinding::new(table_index, i as u64);
                    let target_binding = ColumnBinding::new(table_index, found_lhs_index as u64);
                    updater.replace_bindings.push((source_binding, target_binding));
                    trailing_slot_to_lhs.insert(source_binding, found_lhs_index);
                }
            }
        }

        // drop the trailing delimiter columns and store all shifted payload bindings
        for projection_path in &projection_paths {
            let projection = at_mut(plan, projection_path)?;
            let LogicalKind::Projection { table_index } = projection.kind else {
                return Err(missing());
            };
            let payload_count = projection.expressions.len() - self.distinct_unnest_count;
            projection.expressions.truncate(payload_count);
            for i in 0..payload_count as u64 {
                updater.replace_bindings.push((
                    ColumnBinding::new(table_index, i),
                    ColumnBinding::new(table_index, i + shift),
                ));
            }
        }

        // update all bindings by shifting them
        updater.visit_operator(plan);
        updater.replace_bindings.clear();

        // update all bindings coming from the LHS to RHS bindings
        let top_projection_path = projection_paths.first().ok_or_else(missing)?;
        let top_projection = at(plan, top_projection_path)?;
        let LogicalKind::Projection {
            table_index: top_projection_index,
        } = top_projection.kind
        else {
            return Err(missing());
        };
        let stop_operator = top_projection.node_id();
        let source_lhs_bindings: Vec<ColumnBinding> =
            self.lhs_bindings.iter().map(|lhs| lhs.binding).collect();
        // References above the RHS projection path should point at the LHS columns exposed
        // by the top projection. Expressions inside the path itself still need to bind
        // against their child; those are repaired below as each projection gets the LHS
        // columns prepended.
        let mut lhs_replacer = ColumnBindingReplacer::default();
        for (i, lhs) in self.lhs_bindings.iter().enumerate() {
            lhs_replacer
                .replacement_bindings
                .push(ReplacementBinding::with_type(
                    lhs.binding,
                    ColumnBinding::new(top_projection_index, i as u64),
                    lhs.ty.clone(),
                ));
        }
        lhs_replacer.visit_operator_until(plan, Some(stop_operator));

        // add the LHS expressions to each LOGICAL_PROJECTION
        for projection_path in projection_paths.iter().rev() {
            let projection = at_mut(plan, projection_path)?;
            let LogicalKind::Projection { table_index } = projection.kind else {
                return Err(missing());
            };
            // temporarily store the existing expressions
            let mut existing_expressions = std::mem::take(&mut projection.expressions);
            let mut child_lhs_replacer = ColumnBindingReplacer::default();
            for (source, lhs) in source_lhs_bindings.iter().zip(&self.lhs_bindings) {
                if *source == lhs.binding {
                    continue;
                }
                child_lhs_replacer
                    .replacement_bindings
                    .push(ReplacementBinding::with_type(
                        *source,
                        lhs.binding,
                        lhs.ty.clone(),
                    ));
            }
            for expression in &mut existing_expressions {
                child_lhs_replacer.visit_expression(expression);
            }
            // add the new expressions
            for (index, lhs) in self.lhs_bindings.iter_mut().enumerate() {
                projection.expressions.push(Expression::column_ref(
                    lhs.alias.clone(),
                    lhs.ty.clone(),
                    lhs.binding,
                    0,
                ));
                // update the table index
                lhs.binding = ColumnBinding::new(table_index, index as u64);
            }
            // add the existing expressions again
            projection.expressions.extend(existing_expressions);
            projection.resolve_operator_types()?;
        }
        Ok(())
    }

    /// DuckDB's `UpdateBoundUnnestBindings`: the UNNEST's references to the deduplicated
    /// input now read the delim columns of its new input.
    fn update_bound_unnest_bindings(
        &self,
        updater: &mut PlanUpdater,
        topmost: &mut LogicalOperator,
    ) -> Result<()> {
        // traverse LOGICAL_PROJECTION(s)
        let mut current = topmost.children.first_mut().ok_or_else(missing)?;
        while current.operator_type() == LogicalOperatorType::LogicalProjection {
            current = current.children.first_mut().ok_or_else(missing)?;
        }
        // found the LOGICAL_UNNEST
        if current.operator_type() != LogicalOperatorType::LogicalUnnest || current.children.len() != 1 {
            return Err(missing());
        }
        let mut unnest_columns = current.children[0].column_bindings();
        for (index, delim_binding) in self.delim_columns.iter().enumerate() {
            if let Some(position) = unnest_columns
                .iter()
                .position(|binding| binding.table_index == delim_binding.table_index)
            {
                updater.replace_bindings.push((
                    ColumnBinding::new(self.overwritten_table_index, index as u64),
                    *delim_binding,
                ));
                unnest_columns.remove(position);
            }
        }
        // update bindings
        for expression in &mut current.expressions {
            updater.visit_expression(expression);
        }
        updater.replace_bindings.clear();
        Ok(())
    }

    /// DuckDB's `GetDelimColumns`.
    fn get_delim_columns(&mut self, delim_join: &LogicalOperator) -> Result<()> {
        let LogicalKind::ComparisonJoin(join) = &delim_join.kind else {
            return Err(missing());
        };
        for column in &join.duplicate_eliminated_columns {
            let ExpressionKind::ColumnRef(column) = &column.kind else {
                return Err(Error::internal(
                    "UnnestRewriter: delim column is not a column reference",
                ));
            };
            self.delim_columns.push(column.binding);
        }
        Ok(())
    }

    /// DuckDB's `GetLHSExpressions`: the input's columns, named after a projection's
    /// expressions.
    fn get_lhs_expressions(&mut self, op: &mut LogicalOperator) -> Result<()> {
        op.resolve_operator_types()?;
        let bindings = op.column_bindings();
        // we can easily extract the alias for LOGICAL_PROJECTION(s)
        let set_alias = op.operator_type() == LogicalOperatorType::LogicalProjection
            && op.expressions.len() == op.types.len();
        for (index, (binding, ty)) in bindings.iter().zip(&op.types).enumerate() {
            let alias = if set_alias {
                op.expressions[index].alias.clone()
            } else {
                roastedduck_common::ByteString::new()
            };
            self.lhs_bindings.push(LhsBinding {
                binding: *binding,
                ty: ty.clone(),
                alias,
            });
        }
        Ok(())
    }
}

/// Rewrites the lateral UNNESTs of `plan` (DuckDB's `UnnestRewriter::Optimize`).
pub fn rewrite_unnests(context: &ClientContext, plan: &mut LogicalOperator) -> Result<()> {
    UnnestRewriter::new(context).optimize(plan)
}
