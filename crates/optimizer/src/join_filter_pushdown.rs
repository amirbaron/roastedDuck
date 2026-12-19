//! Finding the table scans that a run-time filter on some columns can be pushed into
//! (DuckDB's `JoinFilterPushdownOptimizer::GetPushdownFilterTargets`).

mod cte;

use roastedduck_planner::{
    ColumnBinding, Expression, ExpressionKind, LogicalKind, LogicalOperator, LogicalOperatorType,
};
use roastedduck_types::{LogicalType, LogicalTypeId};

use std::sync::Arc;

use roastedduck_ast::{ExpressionType, JoinType};
use roastedduck_planner::operator::{JoinFilter, JoinFilterTarget};
use roastedduck_storage::table_filter::DynamicTableFilterSet;

use crate::filter_pushdown::supports_filter_pushdown;

/// A column a run-time filter applies to (DuckDB's `JoinFilterPushdownColumn`).
#[derive(Clone, Debug)]
pub struct PushdownColumn {
    /// The column as seen by the operator being searched.
    pub binding: ColumnBinding,
    /// The scan's type of the column, once a scan is reached.
    pub storage_type: Option<LogicalType>,
}

/// A scan that can receive a run-time filter (DuckDB's `PushdownFilterTarget`).
#[derive(Clone, Debug)]
pub struct PushdownFilterTarget {
    /// The child indexes leading from the searched operator to the scan.
    pub path: Vec<usize>,
    pub columns: Vec<PushdownColumn>,
}

/// Whether a filter on `expression` can be pushed through it; updates `column` to the
/// column below (DuckDB's `PushdownJoinFilterExpression`). Casts are only crossed when
/// `allow_casts` is set.
pub fn pushdown_expression(expression: &Expression, column: &mut PushdownColumn, allow_casts: bool) -> bool {
    let ty = &expression.return_type;
    if is_nested(ty) || ty.id() == LogicalTypeId::Interval {
        return false;
    }
    match &expression.kind {
        ExpressionKind::ColumnRef(reference) => {
            column.binding = reference.binding;
            true
        }
        ExpressionKind::Cast(cast) if allow_casts => {
            let source = &cast.child.return_type;
            let small_integral = |ty: &LogicalType| {
                is_integral(ty) && ty.physical_type().size() <= roastedduck_types::PhysicalType::Int64.size()
            };
            if !small_integral(source) || !small_integral(ty) {
                return false;
            }
            pushdown_expression(&cast.child, column, allow_casts)
        }
        _ => false,
    }
}

/// DuckDB's `LogicalType::IsNested`.
fn is_nested(ty: &LogicalType) -> bool {
    matches!(
        ty.id(),
        LogicalTypeId::Struct
            | LogicalTypeId::Tuple
            | LogicalTypeId::List
            | LogicalTypeId::Map
            | LogicalTypeId::Array
            | LogicalTypeId::Union
    )
}

/// DuckDB's `LogicalType::IsIntegral`.
fn is_integral(ty: &LogicalType) -> bool {
    matches!(
        ty.id(),
        LogicalTypeId::TinyInt
            | LogicalTypeId::SmallInt
            | LogicalTypeId::Integer
            | LogicalTypeId::BigInt
            | LogicalTypeId::UTinyInt
            | LogicalTypeId::USmallInt
            | LogicalTypeId::UInteger
            | LogicalTypeId::UBigInt
            | LogicalTypeId::HugeInt
            | LogicalTypeId::UHugeInt
    )
}

/// How a run-time filter may be pushed down.
#[derive(Clone, Copy, Debug)]
pub struct PushdownOptions {
    /// Whether integral casts may be crossed (the filter value is cast to the scan type).
    pub allow_casts: bool,
    /// Whether LIMIT and Top-N may be crossed: only for filters that cannot change which
    /// rows those keep (the Top-N's own boundary).
    pub through_limits: bool,
    /// Whether secure views may be crossed (DuckDB 2.0.1's `cross_secure_views`): only by
    /// the join filter pushdown, whose filter enters the view as a pushed `WHERE` filter
    /// would and cannot fail. Other callers act on what they find (a target's estimate),
    /// which must not depend on a view's contents.
    pub cross_secure_views: bool,
}

/// Collects the scans below `op` that a filter on `columns` can be pushed into.
pub fn get_pushdown_filter_targets(
    op: &LogicalOperator,
    columns: Vec<PushdownColumn>,
    options: PushdownOptions,
    path: &mut Vec<usize>,
    targets: &mut Vec<PushdownFilterTarget>,
) {
    let allow_casts = options.allow_casts;
    let mut recurse =
        |child: usize, columns: Vec<PushdownColumn>, targets: &mut Vec<PushdownFilterTarget>| {
            if let Some(node) = op.children.get(child) {
                path.push(child);
                get_pushdown_filter_targets(node, columns, options, path, targets);
                path.pop();
            }
        };
    match op.operator_type() {
        LogicalOperatorType::LogicalLimit | LogicalOperatorType::LogicalTopN => {
            if options.through_limits {
                recurse(0, columns, targets);
            }
        }
        LogicalOperatorType::LogicalSecureView => {
            if options.cross_secure_views {
                recurse(0, columns, targets);
            }
        }
        LogicalOperatorType::LogicalFilter
        | LogicalOperatorType::LogicalOrderBy
        | LogicalOperatorType::LogicalDistinct
        | LogicalOperatorType::LogicalComparisonJoin
        | LogicalOperatorType::LogicalCrossProduct => recurse(0, columns, targets),
        LogicalOperatorType::LogicalUnnest => {
            if let LogicalKind::Unnest { unnest_index } = op.kind
                && columns
                    .iter()
                    .any(|column| column.binding.table_index == unnest_index)
            {
                return;
            }
            recurse(0, columns, targets);
        }
        LogicalOperatorType::LogicalExcept
        | LogicalOperatorType::LogicalIntersect
        | LogicalOperatorType::LogicalUnion => {
            let LogicalKind::SetOperation { table_index, .. } = op.kind else {
                return;
            };
            if columns
                .iter()
                .any(|column| column.binding.table_index != table_index)
            {
                return;
            }
            for (index, child) in op.children.iter().enumerate() {
                let bindings = child.column_bindings();
                let child_columns: Option<Vec<PushdownColumn>> = columns
                    .iter()
                    .map(|column| {
                        bindings
                            .get(column.binding.column_index as usize)
                            .map(|&binding| PushdownColumn {
                                binding,
                                storage_type: None,
                            })
                    })
                    .collect();
                let Some(child_columns) = child_columns else {
                    return;
                };
                recurse(index, child_columns, targets);
                if op.operator_type() == LogicalOperatorType::LogicalExcept {
                    break;
                }
            }
        }
        LogicalOperatorType::LogicalGet => {
            let LogicalKind::Get(get) = &op.kind else {
                return;
            };
            if !supports_filter_pushdown(get) {
                return;
            }
            let bindings = op.column_bindings();
            let mut columns = columns;
            for column in &mut columns {
                if column.binding.table_index != get.table_index {
                    return;
                }
                let position = bindings
                    .iter()
                    .position(|binding| binding.column_index == column.binding.column_index);
                column.storage_type = position
                    .and_then(|_| get.column_ids.get(column.binding.column_index as usize))
                    .map(|id| get.column_type(id));
            }
            targets.push(PushdownFilterTarget {
                path: path.clone(),
                columns,
            });
        }
        LogicalOperatorType::LogicalProjection => {
            let LogicalKind::Projection { table_index } = op.kind else {
                return;
            };
            let mut columns = columns;
            for column in &mut columns {
                if column.binding.table_index != table_index {
                    return;
                }
                let Some(expression) = op.expressions.get(column.binding.column_index as usize) else {
                    return;
                };
                if !pushdown_expression(expression, column, allow_casts) {
                    return;
                }
            }
            recurse(0, columns, targets);
        }
        LogicalOperatorType::LogicalAggregateAndGroupBy => {
            let LogicalKind::Aggregate(aggregate) = &op.kind else {
                return;
            };
            let mut columns = columns;
            for column in &mut columns {
                if column.binding.table_index != aggregate.group_index {
                    return;
                }
                let Some(expression) = aggregate.groups.get(column.binding.column_index as usize) else {
                    return;
                };
                if !pushdown_expression(expression, column, allow_casts) {
                    return;
                }
            }
            recurse(0, columns, targets);
        }
        _ => {}
    }
}

/// The operator at `path` below `op`.
pub fn operator_at_path<'a>(op: &'a mut LogicalOperator, path: &[usize]) -> Option<&'a mut LogicalOperator> {
    let mut node = op;
    for &index in path {
        node = node.children.get_mut(index)?;
    }
    Some(node)
}

/// Sets up the run-time filters of every hash join in `plan` (DuckDB's
/// `JoinFilterPushdownOptimizer`): the probe-side scans get `>= min` / `<= max` filters
/// that the join fills from its build keys.
pub fn push_join_filters(plan: &mut LogicalOperator) -> roastedduck_common::Result<()> {
    // Ordinary joins normalize equality condition indexes before the
    // shared scans attach additional targets to those same conditions.
    if visit_joins(plan) {
        cte::collect(plan)?;
    }
    Ok(())
}

fn visit_joins(plan: &mut LogicalOperator) -> bool {
    if let LogicalKind::ComparisonJoin(join) = &plan.kind
        && join.operator_type == LogicalOperatorType::LogicalComparisonJoin
    {
        generate_join_filters(plan);
    }
    let mut can_share = !matches!(plan.kind, LogicalKind::RecursiveCte { .. });
    for child in &mut plan.children {
        can_share &= visit_joins(child);
    }
    can_share
}

/// Whether the join type lets the probe side be filtered by the build keys: MARK/SINGLE
/// cannot change the probe cardinality, LEFT/OUTER keep every probe row (DuckDB 2.0.1's
/// `JoinTypeIsSupported`, which no longer excludes `RIGHT_SEMI`: a probe row without a key on
/// the build side matches nothing there either).
const fn join_type_allows_filters(join_type: JoinType) -> bool {
    !matches!(
        join_type,
        JoinType::Mark
            | JoinType::Single
            | JoinType::Left
            | JoinType::Outer
            | JoinType::Anti
            | JoinType::RightAnti
    )
}

/// Whether `op` drops rows of its input somewhere: a filter, a Top-N, or a scan with
/// table filters (DuckDB's `IsFiltering`).
fn is_filtering(op: &LogicalOperator) -> bool {
    match &op.kind {
        LogicalKind::Get(get) => !get.table_filters.is_empty(),
        LogicalKind::Filter { .. } | LogicalKind::TopN { .. } => true,
        _ => op.children.iter().any(is_filtering),
    }
}

/// DuckDB's `GenerateJoinFilters`.
fn generate_join_filters(op: &mut LogicalOperator) {
    let LogicalKind::ComparisonJoin(join) = &mut op.kind else {
        return;
    };
    if !join_type_allows_filters(join.join_type) {
        return;
    }
    // Equalities first, as the physical join orders them, so the indexes stay valid.
    let (equal, other): (Vec<_>, Vec<_>) =
        std::mem::take(&mut join.conditions)
            .into_iter()
            .partition(|condition| {
                matches!(
                    condition.comparison,
                    ExpressionType::CompareEqual | ExpressionType::CompareNotDistinctFrom
                )
            });
    join.conditions = equal;
    join.conditions.extend(other);
    let mut conditions = Vec::new();
    let mut columns = Vec::new();
    if join
        .conditions
        .iter()
        .any(|condition| condition.left.is_volatile())
    {
        // `CanGenerateJoinFilters`.
        return;
    }
    for (index, condition) in join.conditions.iter().enumerate() {
        if !matches!(
            condition.comparison,
            ExpressionType::CompareEqual
                | ExpressionType::CompareLessthan
                | ExpressionType::CompareLessthanorequalto
                | ExpressionType::CompareGreaterthan
                | ExpressionType::CompareGreaterthanorequalto
        ) {
            continue;
        }
        let mut column = PushdownColumn {
            binding: ColumnBinding::default(),
            storage_type: None,
        };
        if !pushdown_expression(&condition.left, &mut column, true) {
            continue;
        }
        columns.push(FilterColumn {
            join_filter: conditions.len(),
            binding: column.binding,
        });
        conditions.push((index, condition.comparison));
    }
    if columns.is_empty() {
        return;
    }
    // 2.0.1's `GetPushdownFilterTargets` with equality propagation, into secure views.
    let mut targets = Vec::new();
    let mut path = vec![0];
    if let Some(probe) = op.children.first() {
        find_filter_targets(
            probe,
            columns,
            &mut path,
            &mut targets,
            Search::Scan,
            Expansion::Required,
        );
    }
    if targets.is_empty() {
        return;
    }
    let build_side = match op.children.get(1) {
        Some(build) if build.operator_type() == LogicalOperatorType::LogicalDelimGet => op.children.first(),
        build => build,
    };
    let build_side_has_filter = build_side.is_some_and(is_filtering);
    let mut join_filters: Vec<JoinFilter> = conditions
        .iter()
        .map(|&(condition, _)| JoinFilter {
            condition,
            targets: Vec::new(),
            build_side_has_filter,
        })
        .collect();
    for target in targets {
        let Some(node) = operator_at_path(op, &target.path) else {
            continue;
        };
        // 2.0.1 `PushdownJoinFilters`: `estimated_scan_cardinality` from the scan's estimate.
        let estimated_scan_cardinality = node.estimated_cardinality.unwrap_or(0);
        let LogicalKind::Get(get) = &mut node.kind else {
            continue;
        };
        // The scan's run-time filter set, shared by every join filtering it.
        let dynamic_filters = Arc::clone(
            get.dynamic_filters
                .get_or_insert_with(|| Arc::new(DynamicTableFilterSet::default())),
        );
        for (column, storage_type) in target.columns {
            join_filters[column.join_filter].targets.push(JoinFilterTarget {
                dynamic_filters: Arc::clone(&dynamic_filters),
                column_index: column.binding.column_index as usize,
                storage_type,
                estimated_scan_cardinality,
            });
        }
    }
    if let LogicalKind::ComparisonJoin(join) = &mut op.kind {
        join.join_filters = join_filters
            .into_iter()
            .filter(|filter| !filter.targets.is_empty())
            .collect();
    }
}

/// A column a join filter applies to, with the filter it belongs to (DuckDB 2.0.1's
/// `JoinFilterPushdownColumn::join_filter_idx`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct FilterColumn {
    join_filter: usize,
    binding: ColumnBinding,
}

/// A scan receiving filters on some columns (2.0.1's `FilterTarget`).
struct FilterTarget {
    path: Vec<usize>,
    columns: Vec<(FilterColumn, LogicalType)>,
}

/// Equal columns: the equi-conditions of inner joins and the column references of
/// projections, both ways (`filter_equality_graph_t`).
type EqualityGraph = std::collections::HashMap<ColumnBinding, Vec<ColumnBinding>>;

fn add_filter_equality(graph: &mut EqualityGraph, left: ColumnBinding, right: ColumnBinding) {
    graph.entry(left).or_default().push(right);
    graph.entry(right).or_default().push(left);
}

/// `FilterTargetContext::CollectEqualities`: the equalities of the region of inner joins,
/// cross products and projections below `op`.
fn collect_equalities(op: &LogicalOperator, graph: &mut EqualityGraph) {
    match &op.kind {
        LogicalKind::ComparisonJoin(join)
            if join.operator_type == LogicalOperatorType::LogicalComparisonJoin && join.join_type == JoinType::Inner =>
        {
            for condition in &join.conditions {
                if condition.comparison != ExpressionType::CompareEqual {
                    continue;
                }
                if let (ExpressionKind::ColumnRef(left), ExpressionKind::ColumnRef(right)) =
                    (&condition.left.kind, &condition.right.kind)
                    && left.depth == 0
                    && right.depth == 0
                    && condition.left.return_type == condition.right.return_type
                {
                    add_filter_equality(graph, left.binding, right.binding);
                }
            }
        }
        LogicalKind::CrossProduct => {}
        LogicalKind::Projection { table_index } => {
            for (index, expression) in op.expressions.iter().enumerate() {
                if let ExpressionKind::ColumnRef(column) = &expression.kind
                    && column.depth == 0
                {
                    add_filter_equality(graph, ColumnBinding::new(*table_index, index as u64), column.binding);
                }
            }
        }
        _ => return,
    }
    for child in &op.children {
        collect_equalities(child, graph);
    }
}

/// `ExpandEquivalentFilterColumns`: each column with the columns equal to it.
fn expand_equivalent_filter_columns(graph: &EqualityGraph, columns: Vec<FilterColumn>) -> Vec<FilterColumn> {
    if graph.is_empty() {
        return columns;
    }
    let mut seen = std::collections::HashSet::new();
    let mut result: Vec<FilterColumn> = columns.into_iter().filter(|column| seen.insert(column.clone())).collect();
    let mut index = 0;
    while index < result.len() {
        if let Some(equal) = graph.get(&result[index].binding) {
            for binding in equal {
                let inferred = FilterColumn {
                    join_filter: result[index].join_filter,
                    binding: *binding,
                };
                if seen.insert(inferred.clone()) {
                    result.push(inferred);
                }
            }
        }
        index += 1;
    }
    result
}

/// `OperatorHasVolatileExpressions`.
fn has_volatile_expressions(op: &LogicalOperator) -> bool {
    let mut volatile = false;
    op.for_each_expression(|expression| volatile |= expression.is_volatile());
    volatile
}

/// `FilterTargetContext::CanSkipSubtree`: a subtree an empty build side may leave
/// unexecuted (no writes, no CTE scans, nothing volatile).
fn can_skip_subtree(op: &LogicalOperator) -> bool {
    if matches!(
        op.operator_type(),
        LogicalOperatorType::LogicalInsert
            | LogicalOperatorType::LogicalUpdate
            | LogicalOperatorType::LogicalDelete
            | LogicalOperatorType::LogicalMergeInto
            | LogicalOperatorType::LogicalCopyToFile
            | LogicalOperatorType::LogicalCteRef
            | LogicalOperatorType::LogicalRecursiveCte
    ) {
        return false;
    }
    !has_volatile_expressions(op) && op.children.iter().all(can_skip_subtree)
}

/// `FilterTargetPreservesLeftInput`: join types whose left input may be filtered.
const fn preserves_left_input(join_type: JoinType) -> bool {
    matches!(
        join_type,
        JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti | JoinType::Mark | JoinType::Single
    )
}

/// How far `find_filter_targets` expands the columns by equalities.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Expansion {
    Required,
    Complete,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Search {
    Scan,
    Consumer,
    Definition,
}

/// DuckDB 2.0.1's `FindFilterTargets`: the scans below `op` that filters on `columns` can
/// be pushed into, each column on its own; with equality propagation a filter also
/// reaches the columns equal to its column through inner joins.
fn find_filter_targets(
    op: &LogicalOperator,
    columns: Vec<FilterColumn>,
    path: &mut Vec<usize>,
    targets: &mut Vec<FilterTarget>,
    search: Search,
    expansion: Expansion,
) {
    if columns.is_empty() || has_volatile_expressions(op) {
        return;
    }
    let mut child =
        |index: usize, columns: Vec<FilterColumn>, targets: &mut Vec<FilterTarget>, expansion: Expansion| {
            if let Some(node) = op.children.get(index) {
                path.push(index);
                find_filter_targets(node, columns, path, targets, search, expansion);
                path.pop();
            }
        };
    match &op.kind {
        LogicalKind::CteRef {
            table_index,
            chunk_types,
            correlated_columns: 0,
            is_recurring: false,
            ..
        } if search == Search::Consumer => {
            let accepted: Vec<_> = columns
                .into_iter()
                .filter_map(|column| {
                    if column.binding.table_index != *table_index {
                        return None;
                    }
                    let ty = chunk_types.get(column.binding.column_index as usize)?;
                    Some((column, ty.clone()))
                })
                .collect();
            if !accepted.is_empty() {
                targets.push(FilterTarget {
                    path: path.clone(),
                    columns: accepted,
                });
            }
        }
        LogicalKind::Get(get) if search != Search::Consumer => {
            // `FindScanFilterTargets`.
            if !supports_filter_pushdown(get) || get.ordinality_index.is_some() || get.sample_options.is_some() {
                return;
            }
            let bindings = op.column_bindings();
            let mut accepted: Vec<(FilterColumn, LogicalType)> = Vec::new();
            for column in columns {
                if column.binding.table_index != get.table_index
                    || !bindings.iter().any(|binding| binding.column_index == column.binding.column_index)
                {
                    continue;
                }
                let Some(storage_type) = get
                    .column_ids
                    .get(column.binding.column_index as usize)
                    .map(|id| get.column_type(id))
                else {
                    continue;
                };
                if !accepted.iter().any(|(existing, _)| existing == &column) {
                    accepted.push((column, storage_type));
                }
            }
            if !accepted.is_empty() {
                targets.push(FilterTarget {
                    path: path.clone(),
                    columns: accepted,
                });
            }
        }
        LogicalKind::Projection { table_index } => {
            // `PushdownProjectionColumns`: the columns the projection passes through.
            let mut projected = Vec::new();
            for column in columns {
                if column.binding.table_index != *table_index {
                    continue;
                }
                let Some(expression) = op.expressions.get(column.binding.column_index as usize) else {
                    continue;
                };
                let mut below = PushdownColumn {
                    binding: column.binding,
                    storage_type: None,
                };
                if pushdown_expression(expression, &mut below, search == Search::Scan) {
                    projected.push(FilterColumn {
                        join_filter: column.join_filter,
                        binding: below.binding,
                    });
                }
            }
            child(0, projected, targets, Expansion::Required);
        }
        LogicalKind::Aggregate(aggregate) => {
            // `PushdownAggregateColumns`: groups present in every grouping set.
            let mut grouped = Vec::new();
            for column in columns {
                if column.binding.table_index != aggregate.group_index {
                    continue;
                }
                let index = column.binding.column_index;
                if !aggregate.grouping_sets.iter().all(|set| set.contains(&index)) {
                    continue;
                }
                let Some(expression) = aggregate.groups.get(index as usize) else {
                    continue;
                };
                let mut below = PushdownColumn {
                    binding: column.binding,
                    storage_type: None,
                };
                if pushdown_expression(expression, &mut below, search == Search::Scan) {
                    grouped.push(FilterColumn {
                        join_filter: column.join_filter,
                        binding: below.binding,
                    });
                }
            }
            child(0, grouped, targets, Expansion::Required);
        }
        LogicalKind::AnyJoin {
            join_type, condition, ..
        } => {
            // Only left rows whose removal cannot add NULL-extended rows or change volatile
            // predicates.
            if *join_type == JoinType::Inner && !condition.is_volatile() {
                child(0, columns, targets, Expansion::Required);
            }
        }
        LogicalKind::Unnest { unnest_index } => {
            let input = columns
                .into_iter()
                .filter(|column| column.binding.table_index != *unnest_index)
                .collect();
            child(0, input, targets, Expansion::Required);
        }
        LogicalKind::SetOperation {
            operator_type,
            table_index,
            ..
        } => {
            // `FindSetOperationFilterTargets`.
            for index in 0..op.children.len() {
                let bindings = op.children[index].column_bindings();
                let child_columns = columns
                    .iter()
                    .filter(|column| column.binding.table_index == *table_index)
                    .filter_map(|column| {
                        bindings
                            .get(column.binding.column_index as usize)
                            .map(|binding| FilterColumn {
                                join_filter: column.join_filter,
                                binding: *binding,
                            })
                    })
                    .collect();
                child(index, child_columns, targets, Expansion::Required);
                if *operator_type == LogicalOperatorType::LogicalExcept {
                    break;
                }
            }
        }
        LogicalKind::Distinct { distinct_type, .. } => {
            if *distinct_type == roastedduck_planner::DistinctType::Distinct {
                child(0, columns, targets, Expansion::Required);
            }
        }
        LogicalKind::ComparisonJoin(join)
            if join.operator_type == LogicalOperatorType::LogicalComparisonJoin =>
        {
            find_join_filter_targets(
                op,
                Some(join.join_type),
                columns,
                path,
                targets,
                search,
                expansion,
            );
        }
        LogicalKind::CrossProduct => {
            find_join_filter_targets(op, None, columns, path, targets, search, expansion);
        }
        LogicalKind::Window { window_index } => {
            // `FindWindowFilterTargets`: columns every window partitions by.
            let partitioned = columns
                .into_iter()
                .filter(|column| {
                    column.binding.table_index != *window_index
                        && op.expressions.iter().all(|expression| {
                            let ExpressionKind::Window(window) = &expression.kind else {
                                return false;
                            };
                            window.partitions.iter().any(|partition| {
                                matches!(&partition.kind, ExpressionKind::ColumnRef(reference)
                                    if reference.depth == 0 && reference.binding == column.binding)
                            })
                        })
                })
                .collect();
            child(0, partitioned, targets, Expansion::Required);
        }
        LogicalKind::MaterializedCte { .. } => {
            if op.children.first().is_some_and(can_skip_subtree) {
                child(1, columns, targets, Expansion::Required);
            }
        }
        LogicalKind::Order { .. } | LogicalKind::Filter { .. } => child(0, columns, targets, Expansion::Required),
        LogicalKind::SecureView(_) => {
            // A join filter enters the view as a pushed WHERE filter would (it cannot fail).
            child(0, columns, targets, Expansion::Required);
        }
        _ => {}
    }
}

/// `FindJoinFilterTargets`: through the left input of joins that preserve it; through
/// both inputs of inner joins, with the columns equal across them, the right input only
/// when an empty build may skip the left subtree.
fn find_join_filter_targets(
    op: &LogicalOperator,
    join_type: Option<JoinType>,
    columns: Vec<FilterColumn>,
    path: &mut Vec<usize>,
    targets: &mut Vec<FilterTarget>,
    search: Search,
    expansion: Expansion,
) {
    let inner = join_type.is_none_or(|join_type| join_type == JoinType::Inner);
    if !inner && !join_type.is_some_and(preserves_left_input) {
        return;
    }
    let propagate = inner && search != Search::Consumer;
    let columns = if propagate && expansion == Expansion::Required {
        let mut graph = EqualityGraph::new();
        collect_equalities(op, &mut graph);
        expand_equivalent_filter_columns(&graph, columns)
    } else {
        columns
    };
    // Unchanged columns already carry the region's closure.
    let child_expansion = if propagate {
        Expansion::Complete
    } else {
        Expansion::Required
    };
    path.push(0);
    find_filter_targets(
        &op.children[0],
        columns.clone(),
        path,
        targets,
        search,
        child_expansion,
    );
    path.pop();
    if !inner {
        return;
    }
    let mut right_targets = Vec::new();
    path.push(1);
    find_filter_targets(
        &op.children[1],
        columns,
        path,
        &mut right_targets,
        search,
        child_expansion,
    );
    path.pop();
    // An empty build can skip the probe input, including expressions outside the filtered
    // branch.
    if !right_targets.is_empty() && can_skip_subtree(&op.children[0]) {
        targets.extend(right_targets);
    }
}
