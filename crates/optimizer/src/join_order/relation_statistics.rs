//! Statistics of join relations (DuckDB's `RelationStats` and `RelationStatisticsHelper`):
//! cardinalities and per-column distinct counts that feed the cardinality estimator.

use std::collections::{HashMap, HashSet};

use roastedduck_ast::{ExpressionType, JoinType};
use roastedduck_catalog::EntryKind;
use roastedduck_common::ByteString;
use roastedduck_planner::operator::{COLUMN_IDENTIFIER_ROW_ID, ColumnIndex, LogicalAggregate, LogicalGet};
use roastedduck_planner::{
    BoundLimitNode, ClientContext, ColumnBinding, Expression, ExpressionKind, LogicalKind, LogicalOperator,
};
use roastedduck_storage::TableFilter;
use roastedduck_storage::statistics::BaseStatistics;
use roastedduck_types::compare::CompareOp;
use roastedduck_types::{PhysicalType, Value};

/// The selectivity assumed for a filter without statistics (DuckDB's
/// `RelationStatisticsHelper::DEFAULT_SELECTIVITY`).
pub const DEFAULT_SELECTIVITY: f64 = 0.2;

/// A table function's statistics of `column` (`get.function.statistics(context, bind_data,
/// column)`), with its error: corrupt statistics in a file fail the query, as C++'s callback
/// throws.
pub fn try_table_function_statistics(
    get: &LogicalGet,
    column: &ColumnIndex,
) -> roastedduck_common::Result<Option<BaseStatistics>> {
    let Some(statistics) = get.function.statistics.as_ref() else {
        return Ok(None);
    };
    let stats = statistics(get.bind_data.as_deref(), column.index)?
        .and_then(|stats| stats.downcast::<BaseStatistics>().ok())
        .map(|stats| *stats);
    Ok(stats.and_then(|stats| projected_statistics(stats, column)))
}

/// Both storage and table functions report statistics for a root column.
/// Once the scan produces a field, its bounds must follow the same path.
fn projected_statistics(stats: BaseStatistics, column: &ColumnIndex) -> Option<BaseStatistics> {
    if column.is_pushdown_extract() {
        return crate::statistics_propagator::pushdown_extract_statistics(
            &stats,
            column.child_indexes.first()?,
        );
    }
    Some(stats)
}

/// Statistics of a scanned column, excluding row identifiers and generated columns.
pub fn table_column_statistics(
    context: &ClientContext,
    get: &LogicalGet,
    column_index: &ColumnIndex,
) -> Option<BaseStatistics> {
    let column = column_index.index;
    if column == COLUMN_IDENTIFIER_ROW_ID {
        return None;
    }
    if !get.is_native_table() {
        // A table function's own statistics (`get.function.statistics`). Join ordering only
        // estimates with them; the statistics propagator, which runs on every plan with
        // such a scan, raises their errors (`try_table_function_statistics`).
        return try_table_function_statistics(get, column_index).ok().flatten();
    }
    let entry = get.table.as_ref()?;
    let EntryKind::Table(table) = &entry.kind else {
        return None;
    };
    let storage = table.storage.as_ref()?;
    let physical = table.logical_to_physical(usize::try_from(column).ok()?)?;
    let stats = storage.visible_column_statistics(context.transaction.local_storage(), physical)?;
    projected_statistics(stats, column_index)
}

/// DuckDB's DistinctCountSource. An observed domain takes precedence over a
/// span, and a span over a row-count fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DomainSource {
    Cardinality,
    MinMax,
    Observed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DistinctCount {
    pub count: u64,
    pub source: DomainSource,
}

impl DistinctCount {
    pub fn fallback(count: u64) -> Self {
        Self {
            count,
            source: DomainSource::Cardinality,
        }
    }

    fn exact(count: u64) -> Self {
        Self {
            count,
            source: DomainSource::Observed,
        }
    }

    pub fn combine(self, other: Self) -> Self {
        if self.source != other.source {
            return if self.source > other.source { self } else { other };
        }
        let count = if self.source == DomainSource::Cardinality {
            self.count.min(other.count)
        } else {
            self.count.max(other.count)
        };
        Self {
            count,
            source: self.source,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DomainEvidence {
    pub unique: bool,
    pub direct: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct ColumnStats {
    pub binding: ColumnBinding,
    pub name: ByteString,
    pub total: DistinctCount,
    pub current: u64,
    pub evidence: DomainEvidence,
}

impl ColumnStats {
    pub fn new(binding: ColumnBinding, name: impl Into<ByteString>, total: DistinctCount) -> Self {
        Self {
            binding,
            name: name.into(),
            current: total.count,
            total,
            evidence: DomainEvidence::default(),
        }
    }

    fn tighten(&mut self, bound: u64) {
        let bound = bound.min(self.total.count);
        self.current = self.current.min(bound);
        self.evidence.direct = Some(self.evidence.direct.map_or(bound, |n| n.min(bound)));
    }
}

/// The grouping keys of a UNION must come from the same arm. Keep each
/// arm's estimates by ordinal across projections that merely rename them.
#[derive(Clone, Debug)]
struct UnionArm {
    rows: u64,
    domains: Vec<u64>,
}

#[derive(Clone, Debug)]
pub struct RelationStats {
    pub columns: Vec<ColumnStats>,
    pub cardinality: u64,
    pub row_retention: f64,
    pub stats_initialized: bool,
    pub table_name: ByteString,
    arms: Vec<UnionArm>,
}

impl Default for RelationStats {
    fn default() -> Self {
        Self {
            cardinality: 1,
            row_retention: 1.0,
            columns: Vec::new(),
            stats_initialized: false,
            table_name: ByteString::new(),
            arms: Vec::new(),
        }
    }
}

impl RelationStats {
    pub fn new(cardinality: u64, table_name: impl Into<ByteString>) -> Self {
        Self {
            cardinality,
            table_name: table_name.into(),
            stats_initialized: true,
            ..Self::default()
        }
    }

    pub fn position(&self, binding: ColumnBinding) -> Option<usize> {
        self.columns.iter().position(|column| column.binding == binding)
    }

    fn lookup(&self) -> HashMap<ColumnBinding, usize> {
        self.columns
            .iter()
            .enumerate()
            .map(|(i, c)| (c.binding, i))
            .collect()
    }

    pub fn rebind(&mut self, bindings: &[ColumnBinding]) {
        for (column, &binding) in self.columns.iter_mut().zip(bindings) {
            column.binding = binding;
        }
        self.columns.truncate(bindings.len());
    }

    fn cap(&mut self) {
        for column in &mut self.columns {
            column.current = column.current.min(column.total.count).min(self.cardinality);
        }
    }

    pub fn apply_cardinality(&mut self, rows: u64) {
        let old = self.cardinality;
        for column in &mut self.columns {
            column.current = retained_domain(column.current, old, rows).min(column.total.count);
        }
        if rows < old {
            self.row_retention *= rows as f64 / old as f64;
        }
        self.cardinality = rows;
        self.arms.clear();
    }

    pub fn apply_filter(&mut self, predicates: &[Expression]) {
        let rows = self.cardinality;
        self.apply_cardinality(if rows == 0 {
            0
        } else {
            ((rows as f64 * DEFAULT_SELECTIVITY) as u64).max(1)
        });
        for column in &mut self.columns {
            for expr in predicates {
                if let Some(bound) = expression_bound(expr, Some(column.binding)) {
                    column.tighten(bound);
                }
            }
        }
    }

    pub fn apply_limit(&mut self, limit: &BoundLimitNode, offset: &BoundLimitNode) {
        let rows = self.cardinality;
        let available = match offset {
            BoundLimitNode::ConstantValue(n) => rows.saturating_sub(*n),
            _ => rows,
        };
        let requested = match limit {
            BoundLimitNode::ConstantValue(n) => *n,
            BoundLimitNode::ConstantPercentage(p) if *p < 100.0 => (rows as f64 * *p / 100.0) as u64,
            _ => rows,
        };
        self.apply_cardinality(available.min(requested));
    }

    pub fn apply_distinct(&mut self, targets: &[Expression]) {
        let mut counts = Vec::new();
        let mut unique = None;
        if targets.is_empty() {
            counts.extend(self.columns.iter().map(|column| column.current));
            if counts.len() == 1 {
                unique = Some(0);
            }
        } else {
            let lookup = self.lookup();
            for target in targets {
                let index = match &target.kind {
                    ExpressionKind::ColumnRef(column) => lookup.get(&column.binding).copied(),
                    ExpressionKind::Reference(reference) => usize::try_from(reference.index).ok(),
                    ExpressionKind::Constant(_) => {
                        counts.push(self.cardinality.min(1));
                        continue;
                    }
                    _ => return,
                };
                let Some(index) = index.filter(|i| *i < self.columns.len()) else {
                    return;
                };
                counts.push(self.columns[index].current);
                if targets.len() == 1 {
                    unique = Some(index);
                }
            }
        }
        self.cardinality = estimate_groups(&counts, self.cardinality);
        self.cap();
        self.row_retention = 1.0;
        self.arms.clear();
        if let Some(index) = unique {
            self.columns[index].evidence.unique = true;
        }
    }
}

/// Each value occurs input / distinct times on average. Estimate the chance
/// that at least one copy survives, using log1p/expm1 for sparse samples.
fn retained_domain(domain: u64, input: u64, output: u64) -> u64 {
    let count = domain.min(input);
    if count == 0 || output == 0 {
        return 0;
    }
    if output >= input {
        return count;
    }
    let survival = output as f64 / input as f64;
    let multiplicity = input as f64 / count as f64;
    let retained = -(multiplicity * (-survival).ln_1p()).exp_m1();
    ((count as f64 * retained).round() as u64)
        .min(count)
        .min(output)
        .max(1)
}

fn estimate_groups(counts: &[u64], input: u64) -> u64 {
    match counts {
        [] => input / 2,
        [count] => (*count).min(input),
        _ if input == 0 => 0,
        _ => {
            let product = counts.iter().map(|&n| n.max(1) as f64).product::<f64>()
                * 0.95_f64.powf((counts.len() - 1) as f64);
            let fraction = 1.0 - (-(input as f64) / product).exp();
            if fraction == 0.0 {
                input
            } else {
                ((product * fraction) as u64).min(input).max(1)
            }
        }
    }
}

fn non_null_count<'a>(values: impl Iterator<Item = &'a Value>) -> u64 {
    values.filter(|v| !v.is_null()).collect::<HashSet<_>>().len() as u64
}

/// With AND an unsupported predicate can only narrow the result. With OR
/// every alternative needs a bound. Repeated equalities may overestimate.
fn expression_bound(expr: &Expression, target: Option<ColumnBinding>) -> Option<u64> {
    let matches = |operand: &Expression| match &operand.kind {
        ExpressionKind::ColumnRef(c) => target.is_none_or(|t| c.binding == t),
        ExpressionKind::Reference(_) => target.is_none(),
        _ => false,
    };
    match &expr.kind {
        ExpressionKind::Comparison(cmp) if expr.expression_type == ExpressionType::CompareEqual => {
            let constant = if matches(&cmp.left) {
                cmp.right.as_constant()
            } else if matches(&cmp.right) {
                cmp.left.as_constant()
            } else {
                None
            };
            constant.filter(|c| !c.is_null()).map(|_| 1)
        }
        ExpressionKind::Operator(list) if expr.expression_type == ExpressionType::CompareIn => {
            let (column, values) = list.children.split_first()?;
            if !matches(column) {
                return None;
            }
            let values = values
                .iter()
                .map(Expression::as_constant)
                .collect::<Option<Vec<_>>>()?;
            Some(non_null_count(values.into_iter()))
        }
        ExpressionKind::Conjunction(conj) => {
            let mut bounds = conj.children.iter().map(|child| expression_bound(child, target));
            match expr.expression_type {
                ExpressionType::ConjunctionAnd => bounds.flatten().min(),
                ExpressionType::ConjunctionOr => bounds.try_fold(0u64, |sum, n| Some(sum.saturating_add(n?))),
                _ => None,
            }
        }
        _ => None,
    }
}

fn table_bound(filter: &TableFilter) -> Option<u64> {
    match filter {
        TableFilter::ConstantComparison {
            op: CompareOp::Equal,
            constant,
        } if !constant.is_null() => Some(1),
        TableFilter::In(values) => Some(non_null_count(values.iter())),
        TableFilter::And(children) => children.iter().filter_map(table_bound).min(),
        TableFilter::Or(children) => children
            .iter()
            .try_fold(0u64, |sum, child| Some(sum.saturating_add(table_bound(child)?))),
        TableFilter::Expression(filter) => expression_bound(
            &filter
                .as_any()
                .downcast_ref::<roastedduck_planner::operator::ExpressionTableFilter>()?
                .expression,
            None,
        ),
        _ => None,
    }
}

fn span(stats: &BaseStatistics, rows: u64) -> Option<u64> {
    use PhysicalType as P;
    let low = stats.numeric_min()?;
    let high = stats.numeric_max()?;
    let count = match stats.logical_type().physical_type() {
        P::Bool => {
            if low.as_bool()? == high.as_bool()? {
                1
            } else {
                2
            }
        }
        P::Int8 | P::Int16 | P::Int32 | P::Int64 | P::UInt8 | P::UInt16 | P::UInt32 | P::UInt64 => {
            u64::try_from(high.as_i128()?.checked_sub(low.as_i128()?)?)
                .ok()?
                .checked_add(1)?
        }
        _ => return None,
    }
    .min(rows);
    (count > 0 && count != u64::MAX).then_some(count)
}

fn total_domain(stats: &BaseStatistics, rows: u64) -> DistinctCount {
    if stats.distinct_count() > 0 {
        return DistinctCount::exact(stats.distinct_count());
    }
    span(stats, rows).map_or_else(
        || DistinctCount::fallback(rows),
        |count| DistinctCount {
            count,
            source: DomainSource::MinMax,
        },
    )
}

fn is_not_like(filter: &dyn roastedduck_storage::table_filter::ExpressionFilter) -> bool {
    filter
        .as_any()
        .downcast_ref::<roastedduck_planner::operator::ExpressionTableFilter>()
        .is_some_and(|filter| match &filter.expression.kind {
            ExpressionKind::Function(function) => function.function.name.as_bytes() == b"!~~",
            _ => false,
        })
}

fn inspect_table_filter(rows: u64, filter: &TableFilter, stats: &BaseStatistics) -> u64 {
    match filter {
        // A NULL satisfies neither LIKE nor NOT LIKE, so only a column without NULLs may use
        // the complement of LIKE's selectivity.
        TableFilter::Expression(filter)
            if rows > 0 && !stats.can_have_null() && is_not_like(filter.as_ref()) =>
        {
            ((rows as f64 * (1.0 - DEFAULT_SELECTIVITY)) as u64).max(1)
        }
        TableFilter::And(children) => children
            .iter()
            .map(|child| inspect_table_filter(rows, child, stats))
            .min()
            .unwrap_or(rows),
        TableFilter::ConstantComparison {
            op: CompareOp::Equal, ..
        } => {
            let count = total_domain(stats, rows);
            if count.source == DomainSource::Cardinality {
                rows
            } else {
                rows.div_ceil(count.count)
            }
        }
        _ => rows,
    }
}

pub fn extract_get_stats(op: &mut LogicalOperator, context: &ClientContext) -> RelationStats {
    let rows = op.estimate_cardinality();
    let bindings = op.column_bindings();
    let LogicalKind::Get(get) = &op.kind else {
        return RelationStats::default();
    };
    let name = get.table.as_ref().map_or_else(
        || ByteString::from(get.function.name.to_ascii_uppercase()),
        |table| table.name().to_owned(),
    );
    let mut result = RelationStats::new(rows, name.clone());
    let mut filtered = rows;
    let mut has_filter = false;
    for (&index, filter) in &get.table_filters.filters {
        let stats = get
            .column_ids
            .get(index)
            .and_then(|column| table_column_statistics(context, get, column));
        if let Some(stats) = stats {
            if filter.check_statistics(&stats)
                == roastedduck_storage::statistics::FilterPropagateResult::FilterAlwaysTrue
            {
                continue;
            }
            filtered = filtered.min(inspect_table_filter(rows, filter, &stats));
        }
        has_filter |= !filter.is_optional();
    }
    if rows > 0 && filtered == rows && has_filter {
        filtered = ((rows as f64 * DEFAULT_SELECTIVITY) as u64).max(1);
    }
    for binding in bindings {
        let id = get.column_ids.get(binding.column_index as usize);
        let total = id
            .and_then(|id| table_column_statistics(context, get, id))
            .map_or_else(
                || DistinctCount::fallback(rows),
                |stats| total_domain(&stats, rows),
            );
        let column_name = id
            .and_then(|id| get.names.get(id.index as usize))
            .cloned()
            .unwrap_or_else(|| "column".into());
        result.columns.push(ColumnStats::new(
            binding,
            roastedduck_common::byte_format!("{name}.{column_name}"),
            total,
        ));
    }
    result.apply_cardinality(filtered);
    if rows == 0 {
        result.row_retention = 0.0;
    }
    for column in &mut result.columns {
        if let Some(filter) = get
            .table_filters
            .filters
            .get(&(column.binding.column_index as usize))
            && !filter.is_optional()
            && let Some(bound) = table_bound(filter)
        {
            column.tighten(bound);
        }
    }
    op.estimated_cardinality = Some(filtered);
    result
}

/// Trace an expression to a source column, unless the expression itself
/// is constant or volatile. Nested constants do not make the parent constant.
fn source_binding(expr: &Expression) -> Option<ColumnBinding> {
    if let Some(column) = expr.as_column_ref() {
        return Some(column.binding);
    }
    if expr.is_foldable() || expr.is_volatile() {
        return None;
    }
    expr.children().into_iter().find_map(source_binding)
}

pub fn extract_projection_stats(op: &LogicalOperator, child: &RelationStats) -> RelationStats {
    let mut result = RelationStats::new(child.cardinality, op.explain_name());
    result.row_retention = child.row_retention;
    let lookup = child.lookup();
    let mut ordinals = Vec::new();
    for (binding, expr) in op.column_bindings().into_iter().zip(&op.expressions) {
        let source = source_binding(expr).and_then(|b| lookup.get(&b).copied());
        let column = if let Some(index) = source {
            let mut column = child.columns[index].clone();
            column.binding = binding;
            column.name = expr.name();
            if expr.as_column_ref().is_some() {
                ordinals.push(index);
            } else {
                column.evidence = DomainEvidence::default();
            }
            column
        } else {
            let total = if expr.is_foldable() {
                DistinctCount::exact(child.cardinality.min(1))
            } else {
                DistinctCount::fallback(child.cardinality)
            };
            ColumnStats::new(binding, expr.name(), total)
        };
        result.columns.push(column);
    }
    if ordinals.len() == op.expressions.len() {
        result.arms = child
            .arms
            .iter()
            .map(|arm| UnionArm {
                rows: arm.rows,
                domains: ordinals.iter().map(|&i| arm.domains[i]).collect(),
            })
            .collect();
    }
    result
}

pub fn uniform_stats(
    op: &LogicalOperator,
    cardinality: u64,
    distinct: u64,
    name: &str,
    table: &str,
) -> RelationStats {
    let mut result = RelationStats::new(cardinality, table);
    result.columns = op
        .column_bindings()
        .into_iter()
        .map(|binding| ColumnStats::new(binding, name, DistinctCount::fallback(distinct)))
        .collect();
    result
}

pub fn extract_window_stats(op: &LogicalOperator, child: &RelationStats) -> RelationStats {
    let mut result = RelationStats::new(child.cardinality, op.explain_name());
    result.row_retention = child.row_retention;
    let lookup = child.lookup();
    for binding in op.column_bindings() {
        result.columns.push(lookup.get(&binding).map_or_else(
            || ColumnStats::new(binding, "window", DistinctCount::fallback(child.cardinality)),
            |&index| child.columns[index].clone(),
        ));
    }
    result
}

pub fn extract_aggregation_stats(
    aggregate: &LogicalAggregate,
    bindings: &[ColumnBinding],
    child: &RelationStats,
) -> RelationStats {
    let lookup = child.lookup();
    let sources: Vec<_> = aggregate
        .groups
        .iter()
        .map(|group| {
            group
                .as_column_ref()
                .and_then(|c| lookup.get(&c.binding).copied())
        })
        .collect();
    let counts = aggregate
        .grouping_sets
        .iter()
        .map(|set| {
            set.iter()
                .filter_map(|&group| sources.get(group as usize).copied().flatten())
                .map(|idx| child.columns[idx].current.max(1))
                .collect::<Vec<_>>()
        })
        .reduce(|a, b| if b.len() > a.len() { b } else { a })
        .unwrap_or_default();
    let mut rows = if aggregate.groups.is_empty() {
        1
    } else {
        estimate_groups(&counts, child.cardinality)
    };
    let simple =
        aggregate.grouping_sets.len() == 1 && aggregate.grouping_sets[0].len() == aggregate.groups.len();
    if simple && !counts.is_empty() && counts.len() == sources.len() && !child.arms.is_empty() {
        // Combining independent totals would invent combinations between
        // labels from different arms. Bound each product by its own arm.
        let cap = child
            .arms
            .iter()
            .map(|arm| {
                sources.iter().flatten().fold(arm.rows.min(1), |n, &index| {
                    n.saturating_mul(arm.domains[index].max(1)).min(arm.rows)
                })
            })
            .fold(0u64, u64::saturating_add);
        rows = rows.min(cap);
    }
    let mut result = RelationStats::new(rows, "aggregate");
    for (i, &binding) in bindings.iter().enumerate() {
        let mut column = if let Some(Some(index)) = sources.get(i) {
            let mut column = child.columns[*index].clone();
            column.binding = binding;
            if !simple {
                column.evidence = DomainEvidence::default();
            }
            column
        } else {
            let count = if binding.table_index == aggregate.groupings_index {
                rows.min(aggregate.grouping_sets.len().max(1) as u64)
            } else {
                rows
            };
            ColumnStats::new(binding, "aggregate", DistinctCount::fallback(count))
        };
        if i == 0 && simple && aggregate.groups.len() == 1 {
            column.evidence.unique = true;
        }
        result.columns.push(column);
    }
    result.cap();
    result
}

/// Preserve the definition's output order. A CTE reference has its own
/// table index, so rebind the columns by ordinal at the point of use.
pub fn cte_output_stats(definition: &LogicalOperator, stats: &RelationStats) -> RelationStats {
    let mut result = stats.clone();
    result.rebind(&definition.column_bindings());
    result
}

/// Project only the bindings actually returned by the join. Inner
/// equalities constrain all members of an equivalence class to the
/// smallest surviving domain, independently of the chosen join order.
pub fn combine_stats_of_reorderable_operator(
    plan: &LogicalOperator,
    relations: &[RelationStats],
    rows: u64,
    equalities: &[(ColumnBinding, ColumnBinding)],
) -> RelationStats {
    let bindings = plan.column_bindings();
    if let [single] = relations
        && single
            .columns
            .iter()
            .map(|c| c.binding)
            .eq(bindings.iter().copied())
    {
        let mut result = single.clone();
        result.cardinality = rows;
        result.cap();
        return result;
    }
    let mut result = RelationStats::new(rows, plan.explain_name());
    let lookup: HashMap<_, _> = relations
        .iter()
        .flat_map(|r| r.columns.iter().map(|c| (c.binding, c)))
        .collect();
    let mut neighbors: HashMap<_, Vec<_>> = HashMap::new();
    for &(a, b) in equalities {
        if lookup.contains_key(&a) && lookup.contains_key(&b) {
            neighbors.entry(a).or_default().push(b);
            neighbors.entry(b).or_default().push(a);
        }
    }
    let mut bounds = HashMap::new();
    let mut seen = HashSet::new();
    for &binding in neighbors.keys() {
        if !seen.insert(binding) {
            continue;
        }
        let mut members = vec![binding];
        let mut min_domain = u64::MAX;
        let mut i = 0;
        while i < members.len() {
            let member = members[i];
            min_domain = min_domain.min(lookup[&member].current);
            members.extend(neighbors[&member].iter().copied().filter(|b| seen.insert(*b)));
            i += 1;
        }
        for member in members {
            bounds.insert(member, min_domain);
        }
    }
    if let [single] = relations {
        result.row_retention = single.row_retention;
    }
    for binding in bindings {
        let mut column = lookup.get(&binding).map_or_else(
            || ColumnStats::new(binding, "column", DistinctCount::fallback(rows)),
            |&column| column.clone(),
        );
        if relations.len() != 1 {
            column.evidence = DomainEvidence::default();
        }
        if let Some(&bound) = bounds.get(&binding) {
            column.current = column.current.min(bound);
        }
        result.columns.push(column);
    }
    result.cap();
    result
}

pub fn combine_stats_of_non_reorderable_operator(
    op: &LogicalOperator,
    children: &[RelationStats],
) -> RelationStats {
    use roastedduck_planner::LogicalOperatorType as T;
    let mut cards = children.iter().map(|child| child.cardinality);
    let mut rows = cards.clone().max().unwrap_or(0);
    if let LogicalKind::SetOperation { operator_type, .. } = &op.kind {
        rows = match operator_type {
            T::LogicalUnion => cards.fold(0u64, u64::saturating_add),
            T::LogicalExcept => cards.next().unwrap_or(0),
            T::LogicalIntersect => cards.min().unwrap_or(0),
            _ => rows,
        };
        let mut result = RelationStats::new(rows, op.explain_name());
        for (index, binding) in op.column_bindings().into_iter().enumerate() {
            let mut inputs = children.iter().filter_map(|child| child.columns.get(index));
            let mut col = inputs
                .next()
                .cloned()
                .unwrap_or_else(|| ColumnStats::new(binding, "column", DistinctCount::fallback(rows)));
            col.binding = binding;
            col.evidence = DomainEvidence::default();
            for next in inputs {
                match operator_type {
                    T::LogicalUnion => {
                        col.total = DistinctCount::fallback(col.total.count.saturating_add(next.total.count));
                        col.current = col.current.saturating_add(next.current);
                    }
                    T::LogicalIntersect => {
                        col.total = DistinctCount::fallback(col.total.count.min(next.total.count));
                        col.current = col.current.min(next.current);
                    }
                    _ => {}
                }
            }
            result.columns.push(col);
        }
        if *operator_type == T::LogicalUnion
            && children.iter().all(|c| c.columns.len() == result.columns.len())
        {
            for input in children {
                if input.arms.is_empty() {
                    result.arms.push(UnionArm {
                        rows: input.cardinality,
                        domains: input.columns.iter().map(|c| c.current).collect(),
                    });
                } else {
                    result.arms.extend(input.arms.iter().cloned());
                }
            }
        }
        result.cap();
        return result;
    }
    if let [left, right] = children {
        match op.join_type() {
            Some(JoinType::Left) => {
                if let LogicalKind::ComparisonJoin(join) = &op.kind {
                    rows = super::left_join::estimate(join, left, right);
                }
            }
            Some(JoinType::RightAnti | JoinType::RightSemi) => rows = right.cardinality,
            Some(JoinType::Anti | JoinType::Semi | JoinType::Single | JoinType::Mark) => {
                rows = left.cardinality
            }
            _ => {}
        }
    }
    combine_stats_of_reorderable_operator(op, children, rows, &[])
}

/// The comparison type of a join filter, if it contains one.
pub fn comparison_type(filter: &Expression) -> Option<ExpressionType> {
    let mut found = None;
    crate::expression_util::enumerate_expression(filter, &mut |expression| {
        if matches!(expression.kind, ExpressionKind::Comparison(_)) {
            found = Some(expression.expression_type);
        }
    });
    found
}

#[cfg(test)]
mod native_name_tests {
    use super::*;
    #[test]
    fn projection_fallback_keeps_native_column_names() {
        for name in [b"caf\xe9".as_slice(), b"column-\xff", b"a\x80"] {
            let expression = Expression::column_ref(
                name,
                roastedduck_types::LogicalType::INTEGER,
                ColumnBinding {
                    table_index: 1,
                    column_index: 0,
                },
                0,
            );
            let projection = LogicalOperator::new(LogicalKind::Projection { table_index: 2 })
                .with_expressions(vec![expression]);
            let child = RelationStats {
                cardinality: 17,
                ..RelationStats::default()
            };
            let stats = extract_projection_stats(&projection, &child);
            assert_eq!(stats.columns[0].name.as_bytes(), name);
            assert_eq!(stats.columns[0].total, DistinctCount::fallback(17));
            assert_eq!(stats.cardinality, 17);
            assert!(stats.stats_initialized);
        }
    }
}

#[cfg(test)]
mod domain_tests {
    use super::*;
    use roastedduck_types::LogicalType;

    fn column(table: u64) -> Expression {
        Expression::column_ref("x", LogicalType::INTEGER, ColumnBinding::new(table, 0), 0)
    }

    fn equal(table: u64, i: i32) -> Expression {
        Expression::comparison(
            ExpressionType::CompareEqual,
            column(table),
            Expression::constant(Value::integer(i)),
        )
    }

    #[test]
    fn filter_bounds_need_all_alternatives_but_only_one_conjunct() {
        let key = Some(ColumnBinding::new(1, 0));
        let alternatives = vec![equal(1, 3), equal(2, 4)];
        assert_eq!(
            expression_bound(
                &Expression::conjunction(ExpressionType::ConjunctionOr, alternatives.clone()),
                key
            ),
            None
        );
        assert_eq!(
            expression_bound(
                &Expression::conjunction(ExpressionType::ConjunctionAnd, alternatives),
                key
            ),
            Some(1)
        );
        let choices = Expression::operator(
            ExpressionType::CompareIn,
            LogicalType::BOOLEAN,
            vec![
                column(1),
                Expression::constant(Value::integer(7)),
                Expression::constant(Value::integer(7)),
                Expression::constant(Value::null(LogicalType::INTEGER)),
            ],
        );
        assert_eq!(expression_bound(&choices, key), Some(1));
    }

    #[test]
    fn repeated_keys_survive_a_limit_more_often_than_unique_keys() {
        assert_eq!(retained_domain(100, 1000, 100), 65);
        assert_eq!(retained_domain(1000, 1000, 100), 100);
        assert_eq!(retained_domain(u64::MAX, u64::MAX, 1), 1);
        assert_eq!(retained_domain(500, 1000, 0), 0);
        assert_eq!(retained_domain(0, 0, 100), 0);
        assert_eq!(estimate_groups(&[0], 0), 0);
        assert_eq!(estimate_groups(&[25], 25), 25);
    }

    #[test]
    fn projection_lookup_uses_table_and_column() {
        let mut input = RelationStats::new(1000, "input");
        for (table, n) in [(1, 40), (2, 9)] {
            input.columns.push(ColumnStats::new(
                ColumnBinding::new(table, 0),
                "x",
                DistinctCount::exact(n),
            ));
        }
        let projection = LogicalOperator::new(LogicalKind::Projection { table_index: 3 })
            .with_expressions(vec![column(2), column(1)]);
        let output = extract_projection_stats(&projection, &input);
        assert_eq!(output.columns[0].current, 9);
        assert_eq!(output.columns[1].current, 40);
        assert_eq!(output.columns[1].binding, ColumnBinding::new(3, 1));
    }

    #[test]
    fn domain_selection_respects_precision_and_caps_fallbacks() {
        let span = DistinctCount {
            count: 25,
            source: DomainSource::MinMax,
        };
        let observed = DistinctCount::exact(14);
        let large = DistinctCount::fallback(1100);
        let small = DistinctCount::fallback(500);
        for (a, b, expected) in [
            (large, small, small),
            (large, span, span),
            (span, observed, observed),
            (observed, DistinctCount::exact(2), observed),
        ] {
            assert_eq!(a.combine(b), expected);
            assert_eq!(b.combine(a), expected);
        }
    }
}
