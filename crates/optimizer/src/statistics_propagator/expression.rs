//! Statistics of expressions (DuckDB's `statistics/expression/propagate_*.cpp`):
//! comparisons, conjunctions, BETWEENs and NULL tests the statistics decide are folded.

use std::cmp::Ordering;

use roastedduck_ast::ExpressionType;
use roastedduck_common::Result;
use roastedduck_planner::{Expression, ExpressionKind};
use roastedduck_storage::statistics::{
    BaseStatistics, FilterPropagateResult, NumericValue, try_propagate_cast,
};
use roastedduck_types::{LogicalTypeId, PhysicalType, Value};

use super::{StatisticsPropagator, function, has_min_max, numeric_max, numeric_min};
use crate::expression_util::{boolean_value, constant_or_null, try_evaluate_scalar};

/// Whether the comparison treats NULLs as values.
pub(super) const fn is_compare_distinct(comparison: ExpressionType) -> bool {
    matches!(
        comparison,
        ExpressionType::CompareDistinctFrom | ExpressionType::CompareNotDistinctFrom
    )
}

impl StatisticsPropagator<'_> {
    /// The statistics of an expression, simplifying it on the way (DuckDB's
    /// `PropagateExpression`).
    /// `PropagateExpression(unique_ptr<Expression> &)`: the statistics of `expression`,
    /// attached to it for the executor to check under `debug_verify_stats`.
    pub(super) fn propagate_expression(
        &mut self,
        expression: &mut Expression,
    ) -> Result<Option<BaseStatistics>> {
        let stats = self.propagate_expression_class(expression)?;
        if self.optimizer.config.verify_stats
            && self.attach_verification_stats
            && let Some(stats) = &stats
        {
            expression.verification_stats = Some(std::sync::Arc::new(stats.clone()));
        }
        Ok(stats)
    }

    /// `PropagateExpression(Expression &, unique_ptr<Expression> &)`: by expression class.
    fn propagate_expression_class(&mut self, expression: &mut Expression) -> Result<Option<BaseStatistics>> {
        match &expression.kind {
            ExpressionKind::Aggregate(_) => self.propagate_aggregate_expression(expression),
            ExpressionKind::Between(_) => self.propagate_between(expression),
            ExpressionKind::Case(_) => self.propagate_case(expression),
            ExpressionKind::Conjunction(_) => self.propagate_conjunction(expression),
            ExpressionKind::Function(_) => self.propagate_function(expression),
            ExpressionKind::Cast(_) => self.propagate_cast(expression),
            ExpressionKind::Comparison(_) => self.propagate_comparison_expression(expression),
            ExpressionKind::Constant(constant) => Ok(Some(BaseStatistics::from_constant(&constant.value))),
            ExpressionKind::ColumnRef(column) => Ok(self.statistics_map.get(&column.binding).cloned()),
            ExpressionKind::Operator(_) => self.propagate_operator(expression),
            _ => {
                let mut result = Ok(());
                expression.for_each_child_mut(|child| {
                    if result.is_ok() {
                        result = self.propagate_expression(child).map(|_| ());
                    }
                });
                result?;
                Ok(None)
            }
        }
    }

    /// Replaces `expression` by a boolean constant and returns its statistics.
    fn replace_with_boolean(expression: &mut Expression, value: bool) -> BaseStatistics {
        let constant = Value::boolean(value);
        let stats = BaseStatistics::from_constant(&constant);
        *expression = Expression::constant(constant);
        stats
    }

    /// Replaces `expression` by `constant_or_null(value, children...)`.
    fn replace_with_constant_or_null(
        &self,
        expression: &mut Expression,
        children: Vec<Expression>,
        value: bool,
    ) -> Result<()> {
        *expression = constant_or_null(self.optimizer.context(), children, Value::boolean(value))?;
        Ok(())
    }

    /// Whether `left <comparison> right` is decided by the statistics (DuckDB's
    /// `PropagateComparison`).
    pub(super) fn propagate_comparison(
        left: &BaseStatistics,
        right: &BaseStatistics,
        comparison: ExpressionType,
    ) -> FilterPropagateResult {
        let has_null = left.can_have_null() || right.can_have_null();
        if left.logical_type().physical_type() == PhysicalType::Varchar {
            let (Some(left_strings), Some(right_strings)) = (left.string(), right.string()) else {
                return FilterPropagateResult::NoPruningPossible;
            };
            if left.logical_type() != right.logical_type() {
                return FilterPropagateResult::NoPruningPossible;
            }
            let (lmax, rmax) = (left_strings.upper_bound(), right_strings.upper_bound());
            return compare_ranges(
                (left_strings.min(), lmax.as_deref()),
                (right_strings.min(), rmax.as_deref()),
                comparison,
                has_null,
                |left, right| Some(left.cmp(right)),
            );
        }
        if !matches!(
            left.logical_type().physical_type(),
            PhysicalType::Bool
                | PhysicalType::Interval
                | PhysicalType::UInt8
                | PhysicalType::UInt16
                | PhysicalType::UInt32
                | PhysicalType::UInt64
                | PhysicalType::UInt128
                | PhysicalType::Int8
                | PhysicalType::Int16
                | PhysicalType::Int32
                | PhysicalType::Int64
                | PhysicalType::Int128
                | PhysicalType::Float
                | PhysicalType::Double
        ) || !has_min_max(left)
            || !has_min_max(right)
        {
            return FilterPropagateResult::NoPruningPossible;
        }
        // Bounds of different physical types do not compare: nothing can be said.
        compare_ranges(
            (numeric_min(left), numeric_max(left)),
            (numeric_min(right), numeric_max(right)),
            comparison,
            has_null,
            NumericValue::compare,
        )
    }

    /// DuckDB's `PropagateExpression(BoundComparisonExpression)`.
    fn propagate_comparison_expression(
        &mut self,
        expression: &mut Expression,
    ) -> Result<Option<BaseStatistics>> {
        let comparison_type = expression.expression_type;
        let ExpressionKind::Comparison(comparison) = &mut expression.kind else {
            return Ok(None);
        };
        let left_stats = self.propagate_expression(&mut comparison.left)?;
        let right_stats = self.propagate_expression(&mut comparison.right)?;
        // If pruning a CASE arm leaves a literal NULL, the comparison
        // is a typed BOOLEAN NULL even when the other side lacks bounds.
        if !is_compare_distinct(comparison_type)
            && (comparison.left.as_constant().is_some_and(Value::is_null)
                || comparison.right.as_constant().is_some_and(Value::is_null))
            && !expression.is_volatile()
            && !crate::expression_util::can_throw(expression)
            && !expression.contains_barrier()
        {
            let null = Value::null(roastedduck_types::LogicalType::BOOLEAN);
            let stats = BaseStatistics::from_constant(&null);
            *expression = Expression::constant(null);
            return Ok(Some(stats));
        }
        let (Some(left_stats), Some(right_stats)) = (left_stats, right_stats) else {
            return Ok(None);
        };
        match Self::propagate_comparison(&left_stats, &right_stats, comparison_type) {
            FilterPropagateResult::FilterAlwaysTrue => Ok(Some(Self::replace_with_boolean(expression, true))),
            FilterPropagateResult::FilterAlwaysFalse => {
                Ok(Some(Self::replace_with_boolean(expression, false)))
            }
            result @ (FilterPropagateResult::FilterTrueOrNull | FilterPropagateResult::FilterFalseOrNull) => {
                let placeholder = Expression::constant(Value::boolean(true));
                let ExpressionKind::Comparison(comparison) =
                    std::mem::replace(&mut expression.kind, placeholder.kind)
                else {
                    return Ok(None);
                };
                let comparison = *comparison;
                let value = result == FilterPropagateResult::FilterTrueOrNull;
                self.replace_with_constant_or_null(
                    expression,
                    vec![comparison.left, comparison.right],
                    value,
                )?;
                Ok(None)
            }
            FilterPropagateResult::NoPruningPossible => Ok(None),
        }
    }

    /// DuckDB's `PropagateExpression(BoundConjunctionExpression)`: constant children
    /// are pruned or decide the whole conjunction.
    fn propagate_conjunction(&mut self, expression: &mut Expression) -> Result<Option<BaseStatistics>> {
        let is_and = expression.expression_type == ExpressionType::ConjunctionAnd;
        let ExpressionKind::Conjunction(conjunction) = &mut expression.kind else {
            return Ok(None);
        };
        let mut index = 0;
        let mut replacement = None;
        while index < conjunction.children.len() {
            let child = &mut conjunction.children[index];
            self.propagate_expression(child)?;
            if !child.is_foldable() {
                index += 1;
                continue;
            }
            // `TryEvaluateScalar`: a child that fails to evaluate (e.g. a constant division
            // by zero) is left to execution, which may never evaluate it.
            let Some(constant) = try_evaluate_scalar(self.optimizer.context(), child) else {
                index += 1;
                continue;
            };
            let Some(value) = boolean_value(&constant)? else {
                index += 1;
                continue;
            };
            // TRUE in AND / FALSE in OR is pruned; otherwise it decides the result.
            if value == is_and {
                self.removed_expressions = true;
                conjunction.children.remove(index);
                continue;
            }
            replacement = Some(value);
            break;
        }
        if let Some(value) = replacement {
            return Ok(Some(Self::replace_with_boolean(expression, value)));
        }
        if is_and {
            self.simplify_constant_or_null(&mut conjunction.children);
        }
        match conjunction.children.len() {
            0 => Ok(Some(Self::replace_with_boolean(expression, is_and))),
            1 => {
                if let Some(child) = conjunction.children.pop() {
                    *expression = child;
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    /// DuckDB's `PropagateExpression(BoundBetweenExpression)`.
    fn propagate_between(&mut self, expression: &mut Expression) -> Result<Option<BaseStatistics>> {
        use FilterPropagateResult as R;
        let ExpressionKind::Between(between) = &mut expression.kind else {
            return Ok(None);
        };
        let input_stats = self.propagate_expression(&mut between.input)?;
        let lower_stats = self.propagate_expression(&mut between.lower)?;
        let upper_stats = self.propagate_expression(&mut between.upper)?;
        let Some(input_stats) = input_stats else {
            return Ok(None);
        };
        let lower_comparison = between.lower_comparison_type();
        let upper_comparison = between.upper_comparison_type();
        let lower_prune = lower_stats.map_or(R::NoPruningPossible, |lower| {
            Self::propagate_comparison(&input_stats, &lower, lower_comparison)
        });
        let upper_prune = upper_stats.map_or(R::NoPruningPossible, |upper| {
            Self::propagate_comparison(&input_stats, &upper, upper_comparison)
        });
        if lower_prune == R::FilterAlwaysTrue && upper_prune == R::FilterAlwaysTrue {
            Self::replace_with_boolean(expression, true);
            return Ok(None);
        }
        if lower_prune == R::FilterAlwaysFalse || upper_prune == R::FilterAlwaysFalse {
            Self::replace_with_boolean(expression, false);
            return Ok(None);
        }
        let take = |expression: &mut Expression| {
            let placeholder = Expression::constant(Value::boolean(true));
            match std::mem::replace(&mut expression.kind, placeholder.kind) {
                ExpressionKind::Between(between) => Some(*between),
                _ => None,
            }
        };
        if lower_prune == R::FilterFalseOrNull || upper_prune == R::FilterFalseOrNull {
            // FALSE AND NULL is false. Only fold if the other bound
            // cannot disprove the comparison, and only propagate NULLs
            // from the comparison known to be false or NULL.
            let lower_false = lower_prune == R::FilterFalseOrNull;
            let other = if lower_false { upper_prune } else { lower_prune };
            if matches!(other, R::FilterAlwaysTrue | R::FilterTrueOrNull)
                && let Some(between) = take(expression)
            {
                let bound = if lower_false { between.lower } else { between.upper };
                self.replace_with_constant_or_null(expression, vec![between.input, bound], false)?;
            }
        } else if lower_prune == R::FilterTrueOrNull && upper_prune == R::FilterTrueOrNull {
            if let Some(between) = take(expression) {
                self.replace_with_constant_or_null(
                    expression,
                    vec![between.input, between.lower, between.upper],
                    true,
                )?;
            }
        } else if lower_prune == R::FilterAlwaysTrue {
            if let Some(between) = take(expression) {
                *expression = Expression::comparison(upper_comparison, between.input, between.upper);
            }
        } else if upper_prune == R::FilterAlwaysTrue
            && let Some(between) = take(expression)
        {
            *expression = Expression::comparison(lower_comparison, between.input, between.lower);
        }
        Ok(None)
    }

    /// DuckDB's `PropagateExpression(BoundCaseExpression)`: the merged statistics of
    /// the results.
    fn propagate_case(&mut self, expression: &mut Expression) -> Result<Option<BaseStatistics>> {
        let ExpressionKind::Case(case) = &mut expression.kind else {
            return Ok(None);
        };
        let mut result = self.propagate_expression(&mut case.else_expr)?;
        let mut i = 0;
        while i < case.case_checks.len() {
            let check = &mut case.case_checks[i];
            self.propagate_expression(&mut check.when_expr)?;
            if check
                .when_expr
                .as_constant()
                .is_some_and(|v| v.is_null() || v.as_bool() == Some(false))
            {
                case.case_checks.remove(i);
                self.removed_expressions = true;
                continue;
            }
            let then_stats = self.propagate_expression(&mut check.then_expr)?;
            match (then_stats, &mut result) {
                (None, _) => result = None,
                (Some(then_stats), Some(result)) => result.merge(&then_stats),
                (Some(_), None) => {}
            }
            i += 1;
        }
        if case.case_checks.is_empty() {
            *expression = std::mem::replace(&mut case.else_expr, Expression::constant(Value::boolean(false)));
        }
        Ok(result)
    }

    /// DuckDB's `PropagateExpression(BoundCastExpression)`.
    fn propagate_cast(&mut self, expression: &mut Expression) -> Result<Option<BaseStatistics>> {
        let target = expression.return_type.clone();
        let ExpressionKind::Cast(cast) = &mut expression.kind else {
            return Ok(None);
        };
        let Some(child_stats) = self.propagate_expression(&mut cast.child)? else {
            return Ok(None);
        };
        let source = cast.child.return_type.clone();
        let try_cast = cast.try_cast;
        if let Some(stats) =
            function::propagate_constant_inputs(self, expression, std::slice::from_ref(&child_stats))
        {
            return Ok(Some(stats));
        }
        let mut result = try_propagate_cast(&child_stats, &source, &target);
        if try_cast && let Some(result) = &mut result {
            result.set_has_null();
        }
        Ok(result)
    }

    /// DuckDB's `PropagateExpression(BoundFunctionExpression)`.
    fn propagate_function(&mut self, expression: &mut Expression) -> Result<Option<BaseStatistics>> {
        let ExpressionKind::Function(function) = &mut expression.kind else {
            return Ok(None);
        };
        let mut child_stats = Vec::with_capacity(function.children.len());
        for child in &mut function.children {
            let stats = self.propagate_expression(child)?;
            child_stats
                .push(stats.unwrap_or_else(|| BaseStatistics::create_unknown(child.return_type.clone())));
        }
        function::propagate_scalar_function(self, expression, &child_stats)
    }

    /// DuckDB's `PropagateExpression(BoundAggregateExpression)`.
    fn propagate_aggregate_expression(
        &mut self,
        expression: &mut Expression,
    ) -> Result<Option<BaseStatistics>> {
        let ExpressionKind::Aggregate(aggregate) = &mut expression.kind else {
            return Ok(None);
        };
        let mut child_stats = Vec::with_capacity(aggregate.children.len());
        for child in &mut aggregate.children {
            let stats = self.propagate_expression(child)?;
            child_stats
                .push(stats.unwrap_or_else(|| BaseStatistics::create_unknown(child.return_type.clone())));
        }
        function::propagate_aggregate_function(self, expression, &child_stats)
    }

    /// DuckDB's `PropagateExpression(BoundOperatorExpression)`: COALESCE drops
    /// children that are always or never NULL; NULL tests the statistics decide fold.
    fn propagate_operator(&mut self, expression: &mut Expression) -> Result<Option<BaseStatistics>> {
        let expression_type = expression.expression_type;
        let ExpressionKind::Operator(operator) = &mut expression.kind else {
            return Ok(None);
        };
        // Membership in an all-NULL constant list is SQL NULL for every
        // input, including a NULL key. Preserve observable left operands.
        if matches!(
            expression_type,
            ExpressionType::CompareIn | ExpressionType::CompareNotIn
        ) && let [key, candidates @ ..] = operator.children.as_slice()
            && matches!(
                key.kind,
                ExpressionKind::ColumnRef(_) | ExpressionKind::Reference(_)
            )
            && !candidates.is_empty()
            && candidates
                .iter()
                .all(|candidate| candidate.as_constant().is_some_and(Value::is_null))
        {
            let null = Value::null(roastedduck_types::LogicalType::BOOLEAN);
            *expression = Expression::constant(null.clone());
            self.removed_expressions = true;
            return Ok(Some(BaseStatistics::from_constant(&null)));
        }
        let mut child_stats = Vec::with_capacity(operator.children.len());
        let mut all_have_stats = true;
        for child in &mut operator.children {
            let stats = self.propagate_expression(child)?;
            all_have_stats &= stats.is_some();
            child_stats.push(stats);
        }
        if !all_have_stats {
            return Ok(None);
        }
        let mut child_stats: Vec<BaseStatistics> = child_stats.into_iter().flatten().collect();
        match expression_type {
            ExpressionType::OperatorCoalesce => {
                let mut index = 0;
                while index < operator.children.len() {
                    if !child_stats[index].can_have_no_null() {
                        // Always NULL: drop it unless it is the last one.
                        if operator.children.len() > 1 {
                            self.removed_expressions = true;
                            operator.children.remove(index);
                            child_stats.remove(index);
                            continue;
                        }
                    } else if !child_stats[index].can_have_null() {
                        // Never NULL: the later children do not matter.
                        self.removed_expressions |= operator.children.len() > index + 1;
                        operator.children.truncate(index + 1);
                        child_stats.truncate(index + 1);
                        break;
                    }
                    index += 1;
                }
                let mut stats = child_stats.into_iter();
                let Some(mut result) = stats.next() else {
                    return Ok(None);
                };
                if operator.children.len() == 1 {
                    if let Some(child) = operator.children.pop() {
                        *expression = child;
                    }
                } else {
                    for other in stats {
                        result.merge(&other);
                    }
                }
                Ok(Some(result))
            }
            ExpressionType::OperatorIsNull | ExpressionType::OperatorIsNotNull => {
                // Folding removes the child entirely. A variable-size
                // VARIANT conversion can exceed the row-size limit even
                // under TRY_CAST, and volatile children must still run.
                if let Some(child) = operator.children.first()
                    && (child.is_volatile()
                        || child.any(&|expr| {
                            matches!(&expr.kind, ExpressionKind::Cast(cast)
                            if expr.return_type.id() == LogicalTypeId::Variant
                                && cast.child.return_type.id() != LogicalTypeId::Variant
                                && matches!(cast.child.return_type.physical_type(), PhysicalType::Varchar
                                    | PhysicalType::List | PhysicalType::Struct | PhysicalType::Array))
                        }))
                {
                    return Ok(None);
                }
                let is_null = expression_type == ExpressionType::OperatorIsNull;
                let Some(child) = child_stats.first() else {
                    return Ok(None);
                };
                if !child.can_have_null() {
                    return Ok(Some(Self::replace_with_boolean(expression, !is_null)));
                }
                if !child.can_have_no_null() {
                    return Ok(Some(Self::replace_with_boolean(expression, is_null)));
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }
}

/// What the ranges (minimum and maximum, if known) of two operands say about
/// `left <comparison> right` (DuckDB's `PropagateValueComparison`).
fn compare_ranges<T: Copy>(
    (lmin, lmax): (Option<T>, Option<T>),
    (rmin, rmax): (Option<T>, Option<T>),
    comparison: ExpressionType,
    has_null: bool,
    compare: impl Fn(T, T) -> Option<Ordering>,
) -> FilterPropagateResult {
    use FilterPropagateResult as R;
    let order = |left: Option<T>, right: Option<T>| compare(left?, right?);
    let greater = |left, right| order(left, right) == Some(Ordering::Greater);
    let greater_equal = |left, right| matches!(order(left, right), Some(Ordering::Greater | Ordering::Equal));
    let equal = |left, right| order(left, right) == Some(Ordering::Equal);
    let disjoint = || greater(lmin, rmax) || greater(rmin, lmax);
    let (always_true, always_false) = match comparison {
        ExpressionType::CompareEqual => (false, disjoint()),
        ExpressionType::CompareNotequal => (
            disjoint(),
            equal(lmin, lmax) && equal(rmin, rmax) && equal(lmin, rmin),
        ),
        ExpressionType::CompareGreaterthan => (greater(lmin, rmax), greater_equal(rmin, lmax)),
        ExpressionType::CompareGreaterthanorequalto => (greater_equal(lmin, rmax), greater(rmin, lmax)),
        ExpressionType::CompareLessthan => (greater(rmin, lmax), greater_equal(lmin, rmax)),
        ExpressionType::CompareLessthanorequalto => (greater_equal(rmin, lmax), greater(lmin, rmax)),
        _ => (false, false),
    };
    match (always_true, always_false, has_null) {
        (true, _, false) => R::FilterAlwaysTrue,
        (true, _, true) => R::FilterTrueOrNull,
        (_, true, false) => R::FilterAlwaysFalse,
        (_, true, true) => R::FilterFalseOrNull,
        _ => R::NoPruningPossible,
    }
}
