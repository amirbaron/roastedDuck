//! Arbitrary single-column predicates pushed into table scans (DuckDB's
//! `ExpressionFilter`). The planner stores the predicate; the physical planner swaps in
//! an implementation that evaluates it.

use roastedduck_common::{Error, Result};
use roastedduck_storage::TableFilter;
use roastedduck_storage::statistics::{BaseStatistics, FilterPropagateResult, GeometryStats};
use roastedduck_storage::table_filter::ExpressionFilter;
use roastedduck_types::geometry::{self, GeometryExtent};
use roastedduck_types::{LogicalType, LogicalTypeId, Value, Vector};

use crate::ExpressionType;
use crate::expression::{Expression, ExpressionKind};

/// A predicate over one scanned column, which it reads as `BOUND_REF #0` (DuckDB's
/// `ExpressionFilter::expr`).
#[derive(Clone, Debug)]
pub struct ExpressionTableFilter {
    pub expression: Expression,
}

impl ExpressionTableFilter {
    /// The predicate with the column reference named `column_name` (DuckDB's
    /// `ExpressionFilter::ToExpression`).
    pub fn to_expression(&self, column_name: impl AsRef<[u8]>) -> Expression {
        fn replace(expression: &mut Expression, column_name: &[u8]) {
            if matches!(expression.kind, ExpressionKind::Reference(_)) {
                expression.alias = column_name.into();
                return;
            }
            expression.for_each_child_mut(|child| replace(child, column_name));
        }
        let mut expression = self.expression.clone();
        replace(&mut expression, column_name.as_ref());
        expression
    }
}

/// The predicate of an expression filter the planner pushed into a scan.
fn planner_expression(filter: &TableFilter) -> Option<&Expression> {
    match filter {
        TableFilter::Expression(expression_filter) => expression_filter
            .as_any()
            .downcast_ref::<ExpressionTableFilter>()
            .map(|filter| &filter.expression),
        _ => None,
    }
}

/// Whether a scan filter only removes NULLs. DuckDB 2.0.1 keeps every table filter as an
/// expression and tests for `OPERATOR_IS_NOT_NULL` (`Deliminator::HasSelection`,
/// `DelimJoinCTERewriter`'s `HasSelection`); roastedDuck has the dedicated filter and an
/// expression filter of `IS NOT NULL`.
pub fn table_filter_is_not_null(filter: &TableFilter) -> bool {
    match filter {
        TableFilter::IsNotNull => true,
        _ => planner_expression(filter)
            .is_some_and(|expression| expression.expression_type == ExpressionType::OperatorIsNotNull),
    }
}

/// Whether a scan filter is false or NULL whenever its column is NULL (DuckDB 2.0.1's
/// `NotNullExpressionAnalyzer` applies `FilterRejectsNull` to the filter's expression):
/// `IS NOT NULL`, a comparison of the column, an AND with such a child, an OR of them.
pub fn table_filter_rejects_null(filter: &TableFilter) -> bool {
    fn rejects(expression: &Expression) -> bool {
        let is_column = |side: &Expression| matches!(side.kind, ExpressionKind::Reference(_));
        match (&expression.kind, expression.expression_type) {
            (ExpressionKind::Conjunction(conjunction), ExpressionType::ConjunctionAnd) => {
                conjunction.children.iter().any(rejects)
            }
            (ExpressionKind::Conjunction(conjunction), ExpressionType::ConjunctionOr) => {
                !conjunction.children.is_empty() && conjunction.children.iter().all(rejects)
            }
            (ExpressionKind::Operator(operator), ExpressionType::OperatorIsNotNull) => {
                operator.children.first().is_some_and(is_column)
            }
            (
                ExpressionKind::Comparison(comparison),
                ExpressionType::CompareEqual
                | ExpressionType::CompareNotequal
                | ExpressionType::CompareLessthan
                | ExpressionType::CompareGreaterthan
                | ExpressionType::CompareLessthanorequalto
                | ExpressionType::CompareGreaterthanorequalto,
            ) => is_column(&comparison.left) || is_column(&comparison.right),
            _ => false,
        }
    }
    match filter {
        TableFilter::IsNotNull | TableFilter::ConstantComparison { .. } => true,
        TableFilter::And(children) => children.iter().any(table_filter_rejects_null),
        TableFilter::Or(children) => !children.is_empty() && children.iter().all(table_filter_rejects_null),
        _ => planner_expression(filter).is_some_and(rejects),
    }
}

/// `CheckIntersectionFilter` (`geometry_stats.cpp`): whether a bounding-box predicate
/// with the constant `constant` can match rows of geometry statistics `data`.
fn check_intersection_filter(data: &GeometryStats, constant: &Value) -> FilterPropagateResult {
    if constant.is_null() || constant.logical_type().id() != LogicalTypeId::Geometry {
        return FilterPropagateResult::NoPruningPossible;
    }
    let Some(wkb) = constant.as_bytes() else {
        return FilterPropagateResult::NoPruningPossible;
    };
    let mut extent = GeometryExtent::empty();
    match geometry::extent(wkb, &mut extent) {
        // An empty geometry never intersects anything.
        Ok(0) => return FilterPropagateResult::FilterAlwaysFalse,
        Ok(_) => {}
        Err(_) => return FilterPropagateResult::NoPruningPossible,
    }
    if !extent.intersects_xy(&data.extent) {
        return FilterPropagateResult::FilterAlwaysFalse;
    }
    if extent.contains_xy(&data.extent) {
        return FilterPropagateResult::FilterAlwaysTrue;
    }
    FilterPropagateResult::NoPruningPossible
}

/// A GEOMETRY -> GEOMETRY cast only changes the CRS, not the coordinates: the expression
/// it casts.
fn strip_geometry_cast(child: &Expression) -> &Expression {
    if let ExpressionKind::Cast(cast) = &child.kind
        && cast.child.return_type.id() == LogicalTypeId::Geometry
    {
        return &cast.child;
    }
    child
}

/// The value of `constant` when it is a constant compared with the column reference
/// `reference`.
fn constant_and_reference<'a>(constant: &'a Expression, reference: &Expression) -> Option<&'a Value> {
    match (&constant.kind, &reference.kind) {
        (ExpressionKind::Constant(constant), ExpressionKind::Reference(_)) => Some(&constant.value),
        _ => None,
    }
}

/// `GeometryStats::CheckZonemap`: what the statistics of a GEOMETRY column say about a
/// bounding-box predicate (`&&`, `st_intersects_extent`) between the column and a
/// constant.
pub fn geometry_check_zonemap(stats: &BaseStatistics, expression: &Expression) -> FilterPropagateResult {
    let ExpressionKind::Function(function) = &expression.kind else {
        return FilterPropagateResult::NoPruningPossible;
    };
    if expression.return_type != LogicalType::BOOLEAN || function.children.len() != 2 {
        return FilterPropagateResult::NoPruningPossible;
    }
    if function
        .children
        .iter()
        .any(|child| child.return_type.id() != LogicalTypeId::Geometry)
    {
        return FilterPropagateResult::NoPruningPossible;
    }
    let name = function.function.name.as_ref();
    if !["&&", "st_intersects_extent"]
        .iter()
        .any(|predicate| predicate.as_bytes().eq_ignore_ascii_case(name))
    {
        return FilterPropagateResult::NoPruningPossible;
    }
    let lhs = strip_geometry_cast(&function.children[0]);
    let rhs = strip_geometry_cast(&function.children[1]);
    let constant = constant_and_reference(lhs, rhs).or_else(|| constant_and_reference(rhs, lhs));
    if !stats.can_have_no_null() {
        return FilterPropagateResult::FilterAlwaysFalse;
    }
    let Some(data) = stats.geometry() else {
        return FilterPropagateResult::NoPruningPossible;
    };
    if !data.extent.can_prune_xy() {
        return FilterPropagateResult::NoPruningPossible;
    }
    let result = match constant {
        Some(constant) => check_intersection_filter(data, constant),
        None => FilterPropagateResult::NoPruningPossible,
    };
    // NULLs and empty geometries are not in the extent, but never match either.
    if result == FilterPropagateResult::FilterAlwaysTrue
        && (stats.can_have_null() || data.flags.has_empty_geometry())
    {
        return FilterPropagateResult::NoPruningPossible;
    }
    result
}

impl ExpressionFilter for ExpressionTableFilter {
    fn index_comparison(&self) -> Option<(roastedduck_types::compare::CompareOp, Value)> {
        use roastedduck_types::compare::CompareOp;
        let ExpressionKind::Comparison(comparison) = &self.expression.kind else {
            return None;
        };
        let op = match self.expression.expression_type {
            ExpressionType::CompareNotDistinctFrom => CompareOp::Equal,
            ExpressionType::CompareDistinctFrom => CompareOp::NotEqual,
            _ => return None,
        };
        let ((ExpressionKind::Reference(column), ExpressionKind::Constant(constant))
        | (ExpressionKind::Constant(constant), ExpressionKind::Reference(column))) =
            (&comparison.left.kind, &comparison.right.kind)
        else {
            return None;
        };
        (column.index == 0 && !constant.value.is_null()).then(|| (op, constant.value.clone()))
    }

    fn select(&self, _: &Vector, _: usize, _: &mut Vec<u32>) -> Result<()> {
        Err(Error::internal(
            "expression table filter evaluated before physical planning",
        ))
    }

    /// `ExpressionFilter::CheckStatistics`: only GEOMETRY statistics can prune.
    fn check_statistics(&self, stats: &BaseStatistics) -> FilterPropagateResult {
        if stats.geometry().is_some() {
            return geometry_check_zonemap(stats, &self.expression);
        }
        // `IS [NOT] NULL` of the column, from its validity statistics (DuckDB's
        // `ExpressionFilter::CheckStatistics` propagates the expression's statistics).
        if let ExpressionKind::Operator(operator) = &self.expression.kind
            && let [child] = operator.children.as_slice()
            && matches!(child.kind, ExpressionKind::Reference(_))
        {
            let (always_true, always_false) = match self.expression.expression_type {
                ExpressionType::OperatorIsNotNull => (!stats.can_have_null(), !stats.can_have_no_null()),
                ExpressionType::OperatorIsNull => (!stats.can_have_no_null(), !stats.can_have_null()),
                _ => (false, false),
            };
            if always_true {
                return FilterPropagateResult::FilterAlwaysTrue;
            }
            if always_false {
                return FilterPropagateResult::FilterAlwaysFalse;
            }
        }
        FilterPropagateResult::NoPruningPossible
    }

    fn bound_predicate(&self) -> Option<&dyn std::any::Any> {
        Some(&self.expression)
    }

    fn can_throw(&self) -> bool {
        crate::expression::can_throw(&self.expression)
    }

    fn contains_barrier(&self) -> bool {
        self.expression.contains_barrier()
    }

    fn direct_null_check(&self) -> bool {
        matches!(
            self.expression.expression_type,
            ExpressionType::OperatorIsNull | ExpressionType::OperatorIsNotNull
        ) && matches!(&self.expression.kind, ExpressionKind::Operator(op)
                if matches!(op.children.as_slice(), [child] if matches!(child.kind, ExpressionKind::Reference(_))))
    }

    fn checks_null(&self) -> bool {
        self.expression.any(&|expression| {
            matches!(
                expression.expression_type,
                ExpressionType::OperatorIsNull | ExpressionType::OperatorIsNotNull
            )
        })
    }

    fn to_sql(&self, column_name: &[u8]) -> roastedduck_common::ByteString {
        self.to_expression(column_name).to_bytes()
    }

    /// `ExpressionFilter::Serialize`.
    fn serialize(&self, serializer: &mut dyn roastedduck_serde::Serializer) -> Result<()> {
        serializer.write_property(
            100,
            "filter_type",
            &roastedduck_storage::TableFilterType::ExpressionFilter,
        )?;
        serializer.write_property_with_default(200, "expr", &Some(&self.expression))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
