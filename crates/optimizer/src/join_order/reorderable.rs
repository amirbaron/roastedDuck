//! Which operators end a join tree (the helpers of DuckDB's `ExtractJoinRelations`).

use roastedduck_ast::JoinType;
use roastedduck_planner::operator::LogicalComparisonJoin;
use roastedduck_planner::{ColumnBinding, Expression, LogicalKind, LogicalOperator, LogicalOperatorType};

use crate::expression_util::visit_column_refs;

/// Operators that start a relation (DuckDB's `OperatorNeedsRelation`).
pub const fn needs_relation(op_type: LogicalOperatorType) -> bool {
    use LogicalOperatorType as T;
    matches!(
        op_type,
        T::LogicalProjection
            | T::LogicalExpressionGet
            | T::LogicalChunkGet
            | T::LogicalGet
            | T::LogicalUnnest
            | T::LogicalDelimGet
            | T::LogicalAggregateAndGroupBy
            | T::LogicalWindow
            | T::LogicalSample
            | T::LogicalSecureView
    )
}

/// Operators whose inputs are optimized separately (DuckDB's `OperatorIsNonReorderable`).
pub fn is_non_reorderable(op: &LogicalOperator) -> bool {
    use LogicalOperatorType as T;
    // Reordering joins across this filter could change how many times a
    // volatile predicate runs. Its child joins can still be optimized.
    if matches!(op.kind, LogicalKind::Filter { .. }) {
        return op.expressions.iter().any(Expression::is_volatile);
    }
    matches!(
        op.operator_type(),
        T::LogicalUnion
            | T::LogicalExcept
            | T::LogicalIntersect
            | T::LogicalAnyJoin
            | T::LogicalAsofJoin
            // DML operators have side effects and are never reordered away or passed
            // through (a decorrelated row trigger body puts one below a cross product).
            | T::LogicalInsert
            | T::LogicalUpdate
            | T::LogicalDelete
    )
}

fn contains_recurring_reference(op: &LogicalOperator) -> bool {
    matches!(
        op.kind,
        LogicalKind::CteRef {
            is_recurring: true,
            ..
        }
    ) || op.children.iter().any(contains_recurring_reference)
}

fn contains_column(expression: &Expression) -> bool {
    let mut found = false;
    visit_column_refs(expression, &mut |_| found = true);
    found
}

/// Whether the conditions refer to columns of both inputs. DuckDB takes this for granted if
/// both sides of a comparison have columns; `a LEFT JOIN b ON a.x = a.y` has none of `b`.
fn refers_to_both_inputs(join: &LogicalComparisonJoin, children: &[LogicalOperator]) -> bool {
    children.iter().all(|child| {
        let bindings: std::collections::HashSet<ColumnBinding> =
            child.column_bindings().into_iter().collect();
        let mut found = false;
        let mut visit = |expression: &Expression| {
            visit_column_refs(expression, &mut |column| {
                found |= bindings.contains(&column.binding);
            });
        };
        for condition in &join.conditions {
            visit(&condition.left);
            visit(&condition.right);
        }
        join.predicate.iter().for_each(&mut visit);
        found
    })
}

/// Whether a comparison join may be reordered (DuckDB's `JoinIsReorderable`).
pub fn join_is_reorderable(op: &LogicalOperator) -> bool {
    let LogicalKind::ComparisonJoin(join) = &op.kind else {
        return false;
    };
    // A join that selects its output by projection map keeps its place.
    if !join.left_projection_map.is_empty() || !join.right_projection_map.is_empty() {
        return false;
    }
    match join.join_type {
        JoinType::Inner => {}
        // Read the current frontier before the accumulated state is tested against it.
        JoinType::Left | JoinType::Semi | JoinType::Anti
            if !op.children.get(1).is_some_and(contains_recurring_reference) => {}
        _ => return false,
    }
    join.conditions
        .iter()
        .any(|condition| contains_column(&condition.left) && contains_column(&condition.right))
        && refers_to_both_inputs(join, &op.children)
}

/// Whether `op` only projects a reference to a recursive CTE (DuckDB's
/// `IsProjectedRecursiveCTERef`). Like the reference itself, it can be reordered below an
/// equality join, but a cross product or range join may expand the working table at each step.
pub fn is_projected_recursive_reference(op: &LogicalOperator, is_recursive: impl Fn(u64) -> bool) -> bool {
    let mut source = op;
    while let [child] = source.children.as_slice() {
        let op_type = source.operator_type();
        if is_non_reorderable(source)
            || needs_relation(op_type) && op_type != LogicalOperatorType::LogicalProjection
        {
            return false;
        }
        source = child;
    }
    matches!(source.kind, LogicalKind::CteRef { cte_index, .. } if is_recursive(cte_index))
}
