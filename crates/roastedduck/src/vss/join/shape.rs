//! The plans of a nearest-neighbor query per outer row.
//!
//! Its innermost part pairs every vector with every row of the indexed table and computes the
//! distance. Above it, a window with a filter on the row number, or an aggregate, keeps the
//! nearest rows. Either that is one side of a duplicate-eliminating join with the outer rows,
//! or it reads the distinct vectors from a materialized CTE.

use std::collections::{HashMap, HashSet};

use roastedduck_ast::{JoinType, OrderType};
use roastedduck_common::STANDARD_VECTOR_SIZE;
use roastedduck_planner::operator::{LogicalComparisonJoin, LogicalGet};
use roastedduck_planner::{
    ColumnBinding, Expression, ExpressionKind, ExpressionType, LogicalKind, LogicalOperator,
    LogicalOperatorType,
};

use crate::vss::optimize_scan::column;

/// What a column of the plan is.
enum Definition<'a> {
    /// An expression over columns further down.
    Expression(&'a Expression),
    /// The list of the nearest rows' values of an expression.
    List(&'a Expression),
    RowNumber,
}

/// The rows an index join gets, one search for each.
pub(super) struct Outer<'a> {
    pub node: &'a LogicalOperator,
    bindings: Vec<ColumnBinding>,
}

/// A query that an index can answer, if it has one for the distance.
pub(super) struct Shape<'a> {
    pub outer: Outer<'a>,
    /// The scan of the indexed table.
    pub inner: &'a LogicalGet,
    pub limit: usize,
    pub distance: &'a Expression,
    /// An outer row without neighbors stays.
    pub is_left: bool,
    definitions: HashMap<ColumnBinding, Definition<'a>>,
}

/// The nearest rows for each vector, without the join that brings the outer rows back.
struct TopK<'a> {
    limit: usize,
    distance: &'a Expression,
    vectors: &'a LogicalOperator,
    inner: &'a LogicalGet,
    definitions: HashMap<ColumnBinding, Definition<'a>>,
}

fn only_child(node: &LogicalOperator) -> Option<&LogicalOperator> {
    match node.children.as_slice() {
        [child] => Some(child),
        _ => None,
    }
}

fn define<'a>(
    definitions: &mut HashMap<ColumnBinding, Definition<'a>>,
    table_index: u64,
    expressions: &'a [Expression],
) {
    for (expression, position) in expressions.iter().zip(0..) {
        let binding = ColumnBinding::new(table_index, position);
        definitions.insert(binding, Definition::Expression(expression));
    }
}

/// A limit that fits into a vector of results.
fn valid_limit(expression: &Expression) -> Option<usize> {
    let ExpressionKind::Constant(limit) = &expression.kind else {
        return None;
    };
    let limit = usize::try_from(limit.value.as_i128()?).ok()?;
    (1..STANDARD_VECTOR_SIZE).contains(&limit).then_some(limit)
}

/// `row_number() OVER (PARTITION BY vector ORDER BY distance) <= limit`: the limit, the
/// column of the distance and the partition.
fn window_limit<'a>(
    filter: &LogicalOperator,
    window: &'a LogicalOperator,
) -> Option<(usize, ColumnBinding, &'a [Expression])> {
    let LogicalKind::Window { window_index } = window.kind else {
        return None;
    };
    let ([predicate], [row_number]) = (filter.expressions.as_slice(), window.expressions.as_slice()) else {
        return None;
    };
    let (ExpressionKind::Comparison(comparison), ExpressionKind::Window(over)) =
        (&predicate.kind, &row_number.kind)
    else {
        return None;
    };
    let [order] = over.orders.as_slice() else {
        return None;
    };
    if predicate.expression_type != ExpressionType::CompareLessthanorequalto
        || column(&comparison.left) != Some(ColumnBinding::new(window_index, 0))
        || row_number.expression_type != ExpressionType::WindowRowNumber
        || order.order_type != OrderType::Ascending
    {
        return None;
    }
    Some((
        valid_limit(&comparison.right)?,
        column(&order.expression)?,
        over.partitions.as_slice(),
    ))
}

/// Whether `groups` are all columns of `vectors` and nothing else. Only then is a group the
/// rows of one search.
fn is_group_per_vector(
    groups: &[Expression],
    vectors: &LogicalOperator,
    definitions: &HashMap<ColumnBinding, Definition<'_>>,
) -> bool {
    let origin = |group| {
        let mut binding = column(group)?;
        while let Some(Definition::Expression(definition)) = definitions.get(&binding) {
            binding = column(definition)?;
        }
        Some(binding)
    };
    let groups: Option<HashSet<_>> = groups.iter().map(origin).collect();
    groups.is_some_and(|groups| groups == HashSet::from_iter(vectors.column_bindings()))
}

impl<'a> TopK<'a> {
    fn new(mut node: &'a LogicalOperator) -> Option<Self> {
        let mut definitions = HashMap::new();
        loop {
            match node.kind {
                LogicalKind::Projection { table_index } => {
                    define(&mut definitions, table_index, &node.expressions);
                }
                LogicalKind::Unnest { unnest_index } => {
                    define(&mut definitions, unnest_index, &node.expressions);
                }
                LogicalKind::Filter { .. } | LogicalKind::Aggregate(_) => break,
                _ => return None,
            }
            node = only_child(node)?;
        }
        let (limit, distance, groups, input) = if let LogicalKind::Aggregate(aggregate) = &node.kind {
            let ([_], [call]) = (aggregate.groups.as_slice(), node.expressions.as_slice()) else {
                return None;
            };
            let ExpressionKind::Aggregate(arg_min) = &call.kind else {
                return None;
            };
            if !matches!(
                arg_min.function.name.as_ref(),
                "arg_min_nulls_last" | "arg_min" | "min_by"
            ) || arg_min.filter.is_some()
            {
                return None;
            }
            let (row, distance, limit) = match arg_min.children.as_slice() {
                [row, distance] => (Definition::Expression(row), distance, 1),
                [row, distance, limit] => (Definition::List(row), distance, valid_limit(limit)?),
                _ => return None,
            };
            define(&mut definitions, aggregate.group_index, &aggregate.groups);
            definitions.insert(ColumnBinding::new(aggregate.aggregate_index, 0), row);
            (
                limit,
                column(distance)?,
                aggregate.groups.as_slice(),
                only_child(node)?,
            )
        } else {
            let window = only_child(node)?;
            let (limit, distance, partition) = window_limit(node, window)?;
            let LogicalKind::Window { window_index } = window.kind else {
                return None;
            };
            definitions.insert(ColumnBinding::new(window_index, 0), Definition::RowNumber);
            (limit, distance, partition, only_child(window)?)
        };
        let LogicalKind::Projection { table_index } = input.kind else {
            return None;
        };
        define(&mut definitions, table_index, &input.expressions);
        let Some(Definition::Expression(distance)) = definitions.get(&distance) else {
            return None;
        };
        let distance = *distance;
        let product = only_child(input).filter(|node| matches!(node.kind, LogicalKind::CrossProduct))?;
        let [left, right] = product.children.as_slice() else {
            return None;
        };
        let (inner, vectors) = match (&left.kind, &right.kind) {
            (LogicalKind::Get(inner), _) if inner.function.name.as_ref() == "seq_scan" => (inner, right),
            (_, LogicalKind::Get(inner)) => (inner, left),
            _ => return None,
        };
        is_group_per_vector(groups, vectors, &definitions).then_some(Self {
            limit,
            distance,
            vectors,
            inner,
            definitions,
        })
    }
}

impl<'a> Shape<'a> {
    pub fn new(node: &'a LogicalOperator, distinct: &HashSet<u64>) -> Option<Self> {
        if let LogicalKind::ComparisonJoin(join) = &node.kind
            && join.operator_type == LogicalOperatorType::LogicalDelimJoin
        {
            return Self::of_join(node, join);
        }
        let top_k = TopK::new(node)?;
        is_distinct_vector_of_cte(top_k.vectors, distinct).then(|| Self {
            outer: Outer::new(top_k.vectors),
            inner: top_k.inner,
            limit: top_k.limit,
            distance: top_k.distance,
            is_left: false,
            definitions: top_k.definitions,
        })
    }

    fn of_join(node: &'a LogicalOperator, join: &'a LogicalComparisonJoin) -> Option<Self> {
        let is_outer =
            |node: &LogicalOperator| matches!(node.kind, LogicalKind::Get(_)) && node.children.is_empty();
        let (outer, branch) = match node.children.as_slice() {
            [outer, branch] | [branch, outer] if is_outer(outer) => (outer, branch),
            _ => return None,
        };
        let is_left = match join.join_type {
            JoinType::Inner => false,
            JoinType::Left | JoinType::Single if std::ptr::eq(outer, &raw const node.children[0]) => true,
            JoinType::Right if std::ptr::eq(outer, &raw const node.children[1]) => true,
            _ => return None,
        };
        let mut top_k = TopK::new(branch)?;
        let LogicalKind::DelimGet { table_index, .. } = top_k.vectors.kind else {
            return None;
        };
        define(
            &mut top_k.definitions,
            table_index,
            &join.duplicate_eliminated_columns,
        );
        let shape = Self {
            outer: Outer::new(outer),
            inner: top_k.inner,
            limit: top_k.limit,
            distance: top_k.distance,
            is_left,
            definitions: top_k.definitions,
        };
        // The join only finds the outer row of a vector again.
        let finds_row = |left: &Expression, right: &Expression| {
            let (left, right) = (shape.origin(left), shape.origin(right));
            left.is_some() && left == right
        };
        let is_correlation = join.predicate.is_none()
            && join.conditions.iter().all(|condition| {
                condition.comparison == ExpressionType::CompareNotDistinctFrom
                    && finds_row(&condition.left, &condition.right)
            });
        is_correlation.then_some(shape)
    }

    /// What `expression` stands for: an expression that no projection, aggregate or packed row
    /// hides.
    fn uncovered<'b>(&'b self, expression: &'b Expression) -> &'b Expression {
        let covered = match &expression.kind {
            ExpressionKind::Unnest(unnest) => match self.definition(&unnest.child) {
                Some(Definition::List(row)) => Some(*row),
                _ => None,
            },
            ExpressionKind::Function(_) => self.packed_field(expression),
            _ => match self.definition(expression) {
                Some(Definition::Expression(definition)) => Some(*definition),
                _ => None,
            },
        };
        covered.map_or(expression, |covered| self.uncovered(covered))
    }

    fn definition(&self, expression: &Expression) -> Option<&Definition<'a>> {
        self.definitions.get(&column(expression)?)
    }

    /// `struct_extract(struct_pack(a := x), 'a')` is `x`.
    fn packed_field<'b>(&'b self, expression: &'b Expression) -> Option<&'b Expression> {
        let ExpressionKind::Function(extract) = &expression.kind else {
            return None;
        };
        let [row, name] = extract.children.as_slice() else {
            return None;
        };
        let (true, ExpressionKind::Constant(name)) =
            (extract.function.name.as_bytes() == b"struct_extract", &name.kind)
        else {
            return None;
        };
        let row = self.uncovered(row);
        let ExpressionKind::Function(pack) = &row.kind else {
            return None;
        };
        if pack.function.name.as_bytes() != b"struct_pack" {
            return None;
        }
        let name = name.value.to_varchar().ok()?;
        let fields = row.return_type.struct_children()?;
        let position = fields.iter().position(|(field, _)| *field == name)?;
        pack.children.get(position)
    }

    /// The column of the outer rows that `expression` is.
    pub fn origin(&self, expression: &Expression) -> Option<usize> {
        let binding = column(self.uncovered(expression))?;
        self.outer.bindings.iter().position(|outer| *outer == binding)
    }

    /// `expression` over the columns of the index join `join`: those of the indexed table, the
    /// number of the match, and those of the outer rows.
    pub fn over_join(&self, expression: &Expression, join: u64) -> Option<Expression> {
        let uncovered = self.uncovered(expression);
        if uncovered.return_type != expression.return_type {
            return None;
        }
        let mut over_join = uncovered.clone();
        over_join.alias.clone_from(&expression.alias);
        let Some(binding) = column(uncovered) else {
            if matches!(
                uncovered.kind,
                ExpressionKind::ColumnRef(_) | ExpressionKind::Unnest(_)
            ) {
                return None;
            }
            let mut is_known = true;
            over_join.for_each_child_mut(|child| match self.over_join(child, join) {
                Some(over_join) => *child = over_join,
                None => is_known = false,
            });
            return is_known.then_some(over_join);
        };
        let columns = self.inner.column_ids.len();
        let position = match self.definitions.get(&binding) {
            Some(Definition::RowNumber) => columns,
            Some(_) => return None,
            None if binding.table_index == self.inner.table_index => binding.column_index as usize,
            None => columns + 1 + self.outer.bindings.iter().position(|outer| *outer == binding)?,
        };
        let binding = ColumnBinding::new(join, position as u64);
        Some(Expression::column_ref(
            over_join.alias,
            over_join.return_type,
            binding,
            0,
        ))
    }
}

impl<'a> Outer<'a> {
    fn new(node: &'a LogicalOperator) -> Self {
        Self {
            node,
            bindings: node.column_bindings(),
        }
    }
}

/// The CTEs in a plan that have each vector once, by their table index.
pub(super) fn distinct_ctes(plan: &LogicalOperator) -> HashSet<u64> {
    let mut distinct: HashSet<u64> = plan.children.iter().flat_map(distinct_ctes).collect();
    if let LogicalKind::MaterializedCte { table_index, .. } = plan.kind
        && plan
            .children
            .first()
            .is_some_and(|definition| is_distinct(below_projections(definition)))
    {
        distinct.insert(table_index);
    }
    distinct
}

/// Whether a CTE gives each vector once: with a search per row, a second one would double the
/// group.
fn is_distinct_vector_of_cte(node: &LogicalOperator, distinct: &HashSet<u64>) -> bool {
    fn reads_cte(node: &LogicalOperator) -> bool {
        matches!(node.kind, LogicalKind::CteRef { .. }) || node.children.iter().any(reads_cte)
    }
    let node = below_projections(node);
    match &node.kind {
        LogicalKind::CteRef { cte_index, .. } => distinct.contains(cte_index),
        _ => is_distinct(node) && reads_cte(node),
    }
}

/// What projections that only name columns read.
fn below_projections(mut node: &LogicalOperator) -> &LogicalOperator {
    while let LogicalKind::Projection { .. } = node.kind
        && let [child] = node.children.as_slice()
        && node
            .expressions
            .iter()
            .all(|expression| column(expression).is_some())
    {
        node = child;
    }
    node
}

/// `SELECT DISTINCT` of one column.
fn is_distinct(node: &LogicalOperator) -> bool {
    matches!(&node.kind, LogicalKind::Aggregate(aggregate)
        if aggregate.groups.len() == 1 && aggregate.grouping_sets.len() <= 1 && node.expressions.is_empty())
}
