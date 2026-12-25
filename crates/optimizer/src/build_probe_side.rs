//! Choosing the build side of joins (DuckDB's `BuildProbeSideOptimizer`): the right
//! child of a hash join is materialized in the hash table, so the children are swapped
//! when the left one is cheaper to build on.

use roastedduck_ast::JoinType;
use roastedduck_common::Result;
use roastedduck_planner::operator::LogicalComparisonJoin;
use roastedduck_planner::{ColumnBinding, ExpressionType, LogicalKind, LogicalOperator, LogicalOperatorType};
use roastedduck_types::{LogicalType, LogicalTypeId, PhysicalType};

use crate::expression_util::flip_comparison;
use crate::join_filter_pushdown::{is_filtering, join_type_allows_filters, largest_filter_target};

/// Extra row width per (nested) column (DuckDB's `COLUMN_COUNT_PENALTY`).
const COLUMN_COUNT_PENALTY: usize = 2;
/// Extra build cost of a base table when the other side already has joins (DuckDB's
/// `PREFER_RIGHT_DEEP_PENALTY`).
const PREFER_RIGHT_DEEP_PENALTY: f64 = 0.15;
/// The size of a hash table without rows.
const MIN_BUILD_SIZE: f64 = 8.0;
/// `sizeof(ht_entry_t)`.
const HT_ENTRY_SIZE: usize = 8;

/// The run-time filters of a join matter for the choice only if they reach a scan of at least
/// this many rows (DuckDB's `JoinFilterBuildSideHeuristics`).
const MIN_FILTER_TARGET_ROWS: u64 = 1_000_000;
/// How many times more rows the scan must have than the side the filter is made from.
const MIN_TARGET_TO_BUILD_RATIO: u64 = 64;
/// The same of a SEMI join, for both sides.
const MIN_TARGET_TO_SEMI_JOIN_RATIO: u64 = 3;

/// Picks the build side of every join in `plan`.
pub fn optimize_build_probe_side(plan: &mut LogicalOperator, prefer_range_joins: bool) -> Result<()> {
    let mut preferred_on_probe_side = Vec::new();
    row_id_bindings(plan, &mut preferred_on_probe_side);
    plan.resolve_operator_types()?;
    let mut optimizer = BuildProbeSideOptimizer {
        recursive_indexes: Vec::new(),
        preferred_on_probe_side,
        prefer_range_joins,
    };
    optimizer.visit_operator(plan);
    Ok(())
}

/// The bindings of scans that read row ids (likely the target of an UPDATE or DELETE),
/// which are preferably kept on the probe side (DuckDB's `GetRowidBindings`).
fn row_id_bindings(op: &LogicalOperator, bindings: &mut Vec<ColumnBinding>) {
    if let LogicalKind::Get(get) = &op.kind
        && get
            .column_ids
            .iter()
            .any(roastedduck_planner::operator::ColumnIndex::is_row_id_column)
    {
        bindings.extend(op.column_bindings());
    }
    for child in &op.children {
        row_id_bindings(child, bindings);
    }
}

/// The inverse join type for swapped children; `None` for join types that cannot be
/// swapped (DuckDB's `HasInverseJoinType` / `InverseJoinType`).
pub(crate) const fn inverse_join_type(join_type: JoinType) -> Option<JoinType> {
    Some(match join_type {
        JoinType::Left => JoinType::Right,
        JoinType::Right => JoinType::Left,
        JoinType::Semi => JoinType::RightSemi,
        JoinType::Anti => JoinType::RightAnti,
        JoinType::RightSemi => JoinType::Semi,
        JoinType::RightAnti => JoinType::Anti,
        JoinType::Single | JoinType::Mark => return None,
        other => other,
    })
}

struct BuildProbeSideOptimizer {
    recursive_indexes: Vec<u64>,
    preferred_on_probe_side: Vec<ColumnBinding>,
    prefer_range_joins: bool,
}

/// The correlation domain decorrelation attached to a recursive CTE's anchor (DuckDB
/// 2.0.1's `FindCorrelatedDomainAttachment`): a cross product, below projections that pass
/// the correlated columns through, whose right side is exactly the correlated columns the
/// anchor ends with. Returns the number of projections above it.
fn find_correlated_domain_attachment(op: &LogicalOperator) -> Option<usize> {
    let LogicalKind::RecursiveCte {
        correlated_columns,
        column_count,
        ..
    } = &op.kind
    else {
        return None;
    };
    let correlated_count = correlated_columns.len();
    if correlated_count == 0 {
        return None;
    }
    let anchor = op.children.first()?;
    let anchor_bindings = anchor.column_bindings();
    if anchor_bindings.len() as u64 != *column_count || anchor_bindings.len() < correlated_count {
        return None;
    }
    let mut correlated_bindings = anchor_bindings[anchor_bindings.len() - correlated_count..].to_vec();
    let mut current = anchor;
    let mut depth = 0;
    while let LogicalKind::Projection { table_index } = &current.kind {
        for binding in &mut correlated_bindings {
            if binding.table_index != *table_index {
                return None;
            }
            let column = current.expressions.get(binding.column_index as usize)?.as_column_ref()?;
            if column.depth != 0 {
                return None;
            }
            *binding = column.binding;
        }
        if current.children.len() != 1 {
            return None;
        }
        current = &current.children[0];
        depth += 1;
    }
    if !matches!(current.kind, LogicalKind::CrossProduct) {
        return None;
    }
    (current.children.get(1)?.column_bindings() == correlated_bindings).then_some(depth)
}

impl BuildProbeSideOptimizer {
    fn visit_operator(&mut self, op: &mut LogicalOperator) {
        if let LogicalKind::RecursiveCte { table_index, .. } = op.kind
            && op.children.len() == 2
        {
            // FlattenDependentJoins appends the correlation domain to the recursive anchor:
            // both inputs are optimized, the orientation of that attachment is kept.
            if let Some(depth) = find_correlated_domain_attachment(op) {
                let mut current = &mut op.children[0];
                for _ in 0..depth {
                    current = &mut current.children[0];
                }
                for child in &mut current.children {
                    self.visit_operator(child);
                }
            } else {
                self.visit_operator(&mut op.children[0]);
            }
            self.recursive_indexes.push(table_index);
            self.visit_operator(&mut op.children[1]);
            self.recursive_indexes.pop();
            return;
        }
        // Flipping a join below reorders its output columns: keep the projection maps
        // of this operator pointing at the same columns.
        let selected = selected_bindings(op);
        for child in &mut op.children {
            self.visit_operator(child);
        }
        restore_projection_maps(op, &selected);
        match &mut op.kind {
            LogicalKind::ComparisonJoin(join) => match join.operator_type {
                LogicalOperatorType::LogicalDelimJoin => {
                    if inverse_join_type(join.join_type).is_some() {
                        let flipped = self.try_flip_join_children(op);
                        if let LogicalKind::ComparisonJoin(join) = &mut op.kind {
                            join.delim_flipped = flipped;
                        }
                    }
                }
                LogicalOperatorType::LogicalComparisonJoin => match join.join_type {
                    JoinType::Semi | JoinType::Anti => {
                        // There is no inequality RIGHT_SEMI/RIGHT_ANTI join (yet).
                        let has_equality = join.conditions.iter().any(|condition| {
                            matches!(
                                condition.comparison,
                                ExpressionType::CompareEqual | ExpressionType::CompareNotDistinctFrom
                            )
                        });
                        if has_equality && !self.prefer_range_joins {
                            self.try_flip_join_children(op);
                        }
                    }
                    join_type => {
                        if inverse_join_type(join_type).is_some() {
                            self.try_flip_join_children(op);
                        }
                    }
                },
                _ => {}
            },
            LogicalKind::AnyJoin { join_type, .. } => {
                // RIGHT_SEMI/RIGHT_ANTI are not supported for these.
                if !matches!(join_type, JoinType::Semi | JoinType::Anti) {
                    self.try_flip_join_children(op);
                }
            }
            LogicalKind::CrossProduct => {
                self.try_flip_join_children(op);
            }
            _ => {}
        }
    }

    fn contains_recursive_reference(&self, op: &LogicalOperator) -> bool {
        matches!(&op.kind, LogicalKind::CteRef { cte_index, .. } if self.recursive_indexes.contains(cte_index))
            || op
                .children
                .iter()
                .any(|child| self.contains_recursive_reference(child))
    }

    /// Prefer the changing input on the probe side of a hash join. This
    /// decision precedes the size heuristic, even for a small frontier.
    /// A build that emits unmatched rows or depends on correlated values
    /// cannot be shared across iterations.
    fn recursive_probe_side(&self, op: &LogicalOperator) -> Option<bool> {
        fn correlation_sensitive(op: &LogicalOperator) -> bool {
            matches!(
                op.operator_type(),
                LogicalOperatorType::LogicalDelimGet
                    | LogicalOperatorType::LogicalDelimJoin
                    | LogicalOperatorType::LogicalDependentJoin
            ) || op.children.iter().any(correlation_sensitive)
        }

        if self.recursive_indexes.is_empty() || self.prefer_range_joins {
            return None;
        }
        let LogicalKind::ComparisonJoin(join) = &op.kind else { return None };
        if join.operator_type != LogicalOperatorType::LogicalComparisonJoin
            || !join.conditions.iter().any(|condition| {
                matches!(
                    condition.comparison,
                    ExpressionType::CompareEqual | ExpressionType::CompareNotDistinctFrom
                )
            })
        {
            return None;
        }
        let left = self.contains_recursive_reference(&op.children[0]);
        let right = self.contains_recursive_reference(&op.children[1]);
        if left == right {
            return None;
        }
        let oriented = if right {
            inverse_join_type(join.join_type)?
        } else {
            join.join_type
        };
        if matches!(
            oriented,
            JoinType::Outer | JoinType::Right | JoinType::RightAnti | JoinType::RightSemi
        ) || correlation_sensitive(&op.children[usize::from(left)])
        {
            return None;
        }
        Some(right)
    }

    /// Swaps the children when the right one is more expensive to build a hash table on
    /// (DuckDB's `TryFlipJoinChildren`). Returns whether they were swapped.
    fn try_flip_join_children(&self, op: &mut LogicalOperator) -> bool {
        if op.children.len() != 2 {
            return false;
        }
        if let Some(swap) = self.recursive_probe_side(op) {
            if swap {
                flip_children(op);
            }
            return swap;
        }
        let lhs_cardinality = known_or_estimated_cardinality(&mut op.children[0]);
        let rhs_cardinality = known_or_estimated_cardinality(&mut op.children[1]);
        let left_child_joins = child_has_joins(&op.children[0]);
        let right_child_joins = child_has_joins(&op.children[1]);
        // DuckDB takes an input that is estimated empty for smaller than anything else. If the
        // estimate was only rounded down, or both sides are estimated empty, it counts as one row
        // here, and the narrower rows are built.
        let is_estimated = lhs_cardinality.max(rhs_cardinality) > 0;
        let build_size_of = |side: usize, rows: u64| {
            let input = &op.children[side];
            let is_one = rows == 0 && (!is_estimated || is_rounded_to_empty(input));
            build_size(&input.types, if is_one { 1 } else { rows })
        };
        let mut left_side_build_cost = build_size_of(0, lhs_cardinality);
        let mut right_side_build_cost = build_size_of(1, rhs_cardinality);
        let mut swap = false;
        if let LogicalKind::ComparisonJoin(join) = &op.kind
            && join.operator_type == LogicalOperatorType::LogicalComparisonJoin
        {
            let sides = JoinSides {
                join,
                children: &op.children,
            };
            if join_type_allows_filters(join.join_type) {
                right_side_build_cost /= sides.filter_bonus(1, rhs_cardinality);
            }
            if inverse_join_type(join.join_type).is_some_and(join_type_allows_filters) {
                left_side_build_cost /= sides.filter_bonus(0, lhs_cardinality);
            }
            // The left side of a SEMI join is often a small, filtered domain. If it can filter
            // a much larger scan on the right, build on it.
            if join.join_type == JoinType::Semi && is_filtering(&op.children[0]) {
                let target = sides.largest_filter_target(1);
                swap = target >= MIN_FILTER_TARGET_ROWS
                    && target / MIN_TARGET_TO_SEMI_JOIN_RATIO > lhs_cardinality.max(rhs_cardinality);
            }
        }
        // A base table on the right against joins on the left: building on the
        // already-joined tuples is cheaper. Not if both are estimated empty: what was joined is
        // then more likely to be large.
        if is_estimated && right_child_joins == 0 && left_child_joins > 0 {
            right_side_build_cost *= 1.0 + PREFER_RIGHT_DEEP_PENALTY;
        }
        swap |= right_side_build_cost > left_side_build_cost;
        if rhs_cardinality == lhs_cardinality && !self.preferred_on_probe_side.is_empty() {
            // Keep row id bindings on the probe side.
            let in_left =
                overlapping_bindings(&op.children[0].column_bindings(), &self.preferred_on_probe_side);
            let in_right =
                overlapping_bindings(&op.children[1].column_bindings(), &self.preferred_on_probe_side);
            if (swap && in_left > in_right) || (!swap && in_right > in_left) {
                swap = !swap;
            }
        }
        if swap {
            flip_children(op);
        }
        swap
    }
}

/// A comparison join and its inputs.
struct JoinSides<'a> {
    join: &'a LogicalComparisonJoin,
    children: &'a [LogicalOperator],
}

impl JoinSides<'_> {
    /// The rows of the largest scan in `probe` that the join's run-time filters would reach.
    fn largest_filter_target(&self, probe: usize) -> u64 {
        self.join
            .conditions
            .iter()
            .filter(|condition| condition.comparison == ExpressionType::CompareEqual)
            .map(|condition| {
                let key = if probe == 0 {
                    &condition.left
                } else {
                    &condition.right
                };
                largest_filter_target(&self.children[probe], key)
            })
            .max()
            .unwrap_or(0)
    }

    /// How much cheaper it is to build on `build`, a filtered input of `rows` rows, since its
    /// keys filter a large scan of the other input (DuckDB's `DynamicFilterBuildBonus`).
    #[allow(clippy::cast_precision_loss, reason = "a ratio of estimates")]
    fn filter_bonus(&self, build: usize, rows: u64) -> f64 {
        if !is_filtering(&self.children[build]) {
            return 1.0;
        }
        let target = self.largest_filter_target(1 - build);
        if target < MIN_FILTER_TARGET_ROWS || rows > target / MIN_TARGET_TO_BUILD_RATIO {
            return 1.0;
        }
        target as f64 / rows.max(1) as f64
    }
}

/// The cardinality the join order optimizer estimated, else the simple estimate.
fn known_or_estimated_cardinality(op: &mut LogicalOperator) -> u64 {
    match op.estimated_cardinality {
        Some(estimate) => estimate,
        None => op.estimate_cardinality(),
    }
}

/// The input columns the projection maps of `op` select, per child (`None`: no map).
fn selected_bindings(op: &LogicalOperator) -> Vec<Option<Vec<ColumnBinding>>> {
    let select = |child: usize, map: &[u64]| {
        if map.is_empty() {
            return None;
        }
        let bindings = op.children.get(child)?.column_bindings();
        Some(
            map.iter()
                .filter_map(|&index| bindings.get(index as usize).copied())
                .collect(),
        )
    };
    match &op.kind {
        LogicalKind::Filter { projection_map } | LogicalKind::Order { projection_map, .. } => {
            vec![select(0, projection_map)]
        }
        LogicalKind::ComparisonJoin(join) => vec![
            select(0, &join.left_projection_map),
            select(1, &join.right_projection_map),
        ],
        _ => Vec::new(),
    }
}

/// Recomputes the projection maps of `op` for the columns in `selected`, in the
/// children's current column order.
fn restore_projection_maps(op: &mut LogicalOperator, selected: &[Option<Vec<ColumnBinding>>]) {
    let positions =
        |child: Option<&LogicalOperator>, selected: Option<&Vec<ColumnBinding>>| -> Option<Vec<u64>> {
            let selected = selected?;
            let bindings = child?.column_bindings();
            Some(
                bindings
                    .iter()
                    .enumerate()
                    .filter(|(_, binding)| selected.contains(binding))
                    .map(|(position, _)| position as u64)
                    .collect(),
            )
        };
    let first = positions(op.children.first(), selected.first().and_then(Option::as_ref));
    let second = positions(op.children.get(1), selected.get(1).and_then(Option::as_ref));
    match &mut op.kind {
        LogicalKind::Filter { projection_map } | LogicalKind::Order { projection_map, .. } => {
            if let Some(map) = first {
                *projection_map = map;
            }
        }
        LogicalKind::ComparisonJoin(join) => {
            if let Some(map) = first {
                join.left_projection_map = map;
            }
            if let Some(map) = second {
                join.right_projection_map = map;
            }
        }
        _ => {}
    }
}

/// Swaps the children of a join (DuckDB's `FlipChildren`).
fn flip_children(op: &mut LogicalOperator) {
    op.children.swap(0, 1);
    match &mut op.kind {
        LogicalKind::ComparisonJoin(join) => {
            if let Some(inverse) = inverse_join_type(join.join_type) {
                join.join_type = inverse;
            }
            for condition in &mut join.conditions {
                std::mem::swap(&mut condition.left, &mut condition.right);
                condition.comparison = flip_comparison(condition.comparison);
            }
            std::mem::swap(&mut join.left_projection_map, &mut join.right_projection_map);
        }
        LogicalKind::AnyJoin { join_type, .. } => {
            if let Some(inverse) = inverse_join_type(*join_type) {
                *join_type = inverse;
            }
        }
        _ => {}
    }
}

/// How many of `needles` are in `haystack` (DuckDB's `ComputeOverlappingBindings`).
fn overlapping_bindings(haystack: &[ColumnBinding], needles: &[ColumnBinding]) -> usize {
    needles.iter().filter(|needle| haystack.contains(needle)).count()
}

/// The number of joins below `op` along its first children (DuckDB's `ChildHasJoins`).
fn child_has_joins(op: &LogicalOperator) -> usize {
    let Some(first) = op.children.first() else {
        return 0;
    };
    let is_join = match &op.kind {
        LogicalKind::ComparisonJoin(join) => matches!(
            join.operator_type,
            LogicalOperatorType::LogicalComparisonJoin | LogicalOperatorType::LogicalAsofJoin
        ),
        LogicalKind::CrossProduct => true,
        _ => false,
    };
    if is_join && let Some(second) = op.children.get(1) {
        return 1 + child_has_joins(first) + child_has_joins(second);
    }
    child_has_joins(first)
}

/// Whether `op` outputs a join that is estimated empty although its inputs have rows.
fn is_rounded_to_empty(op: &LogicalOperator) -> bool {
    match (&op.kind, op.children.as_slice()) {
        (LogicalKind::Projection { .. } | LogicalKind::Filter { .. }, [input]) => is_rounded_to_empty(input),
        (
            LogicalKind::ComparisonJoin(_) | LogicalKind::AnyJoin { .. } | LogicalKind::CrossProduct,
            inputs,
        ) => !inputs.iter().any(is_exactly_empty),
        _ => false,
    }
}

/// Whether `op` cannot have rows because a table it reads has none.
fn is_exactly_empty(op: &LogicalOperator) -> bool {
    match (&op.kind, op.children.as_slice()) {
        (LogicalKind::Get(_), []) => op.estimated_cardinality == Some(0),
        (LogicalKind::EmptyResult { .. }, _) => true,
        (LogicalKind::Projection { .. } | LogicalKind::Filter { .. }, [input]) => is_exactly_empty(input),
        (LogicalKind::CrossProduct, inputs) => inputs.iter().any(is_exactly_empty),
        (LogicalKind::ComparisonJoin(join), inputs) if join.join_type == JoinType::Inner => {
            inputs.iter().any(is_exactly_empty)
        }
        _ => false,
    }
}

/// The estimated size of a hash table on rows of `types` (DuckDB's `GetBuildSize`): the
/// row width of the tuple layout, penalties for variable-size and nested columns, and
/// the hash table entries.
#[allow(clippy::cast_precision_loss)]
fn build_size(types: &[LogicalType], cardinality: u64) -> f64 {
    let mut types = types.to_vec();
    types.push(LogicalType::UBIGINT); // the hash
    let mut row_width = tuple_row_width(&types, true);
    for ty in &types {
        visit_type(ty, &mut |visited| {
            match physical_type(visited) {
                PhysicalType::Varchar => row_width += 8,
                PhysicalType::List | PhysicalType::Array => row_width += 32,
                _ => {}
            }
            row_width += COLUMN_COUNT_PENALTY;
        });
    }
    row_width += 3 * HT_ENTRY_SIZE;
    (row_width as f64 * cardinality as f64).max(MIN_BUILD_SIZE)
}

/// DuckDB's physical type, where BIT values are strings.
fn physical_type(ty: &LogicalType) -> PhysicalType {
    match ty.physical_type() {
        PhysicalType::Bit => PhysicalType::Varchar,
        other => other,
    }
}

/// DuckDB's `TypeIsConstantSize`.
const fn is_constant_size(ty: PhysicalType) -> bool {
    matches!(
        ty,
        PhysicalType::Bool
            | PhysicalType::Int8
            | PhysicalType::Int16
            | PhysicalType::Int32
            | PhysicalType::Int64
            | PhysicalType::UInt8
            | PhysicalType::UInt16
            | PhysicalType::UInt32
            | PhysicalType::UInt64
            | PhysicalType::Int128
            | PhysicalType::UInt128
            | PhysicalType::Float
            | PhysicalType::Double
            | PhysicalType::Interval
    )
}

/// Whether every column of a tuple layout has a constant size.
fn all_constant(types: &[LogicalType]) -> bool {
    types.iter().all(|ty| match physical_type(ty) {
        PhysicalType::Struct => all_constant(&struct_child_types(ty)),
        other => is_constant_size(other),
    })
}

/// The child types of a STRUCT-backed type (structs and unions, including the tag).
fn struct_child_types(ty: &LogicalType) -> Vec<LogicalType> {
    ty.struct_children()
        .map(|children| children.iter().map(|(_, child)| child.clone()).collect())
        .unwrap_or_default()
}

/// The row width of DuckDB's `TupleDataLayout` for `types` (nullable columns, no
/// aggregates).
fn tuple_row_width(types: &[LogicalType], top_level: bool) -> usize {
    let mut row_width = types.len().div_ceil(8);
    if top_level && !all_constant(types) {
        row_width += 8; // the heap size offset
    }
    for ty in types {
        let physical = physical_type(ty);
        if is_constant_size(physical) || physical == PhysicalType::Varchar {
            row_width += physical.size();
        } else if physical == PhysicalType::Struct {
            row_width += tuple_row_width(&struct_child_types(ty), false);
        } else {
            row_width += 8;
        }
    }
    row_width
}

/// Calls `f` on every type nested in `ty`, then on `ty` (DuckDB's
/// `TypeVisitor::VisitReplace`).
fn visit_type(ty: &LogicalType, f: &mut impl FnMut(&LogicalType)) {
    match ty.id() {
        LogicalTypeId::Struct | LogicalTypeId::Tuple => {
            for (_, child) in ty.struct_children().unwrap_or_default() {
                visit_type(child, f);
            }
        }
        LogicalTypeId::Union => {
            for (_, member) in ty.union_members().unwrap_or_default() {
                visit_type(member, f);
            }
        }
        LogicalTypeId::List | LogicalTypeId::Array => {
            if let Some(child) = ty.child_type() {
                visit_type(child, f);
            }
        }
        LogicalTypeId::Map => {
            if let Some((key, value)) = ty.map_key_value() {
                visit_type(key, f);
                visit_type(value, f);
            }
        }
        _ => {}
    }
    f(ty);
}
