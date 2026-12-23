//! The filters and join conditions that connect relations (DuckDB's `FilterInfo` and
//! `JoinPredicate`).

use roastedduck_ast::{ExpressionType, JoinType};
use roastedduck_planner::{ColumnBinding, Expression, ExpressionKind};

use super::relation_set::SetId;
use crate::expression_util::cast_is_invertible;

/// A column by its relation and its position in the relation's output (and statistics).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RelationColumn {
    pub relation: usize,
    pub column: usize,
}

/// Where a predicate comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PredicateSource {
    /// A comparison between the inputs of a join.
    Comparison,
    /// Another condition of a join.
    Residual,
    /// A filter above the joins.
    Filter,
    /// A filter that must not move below a join: the join decides which rows it sees.
    PinnedFilter,
    /// A filter that must stay above all joins, as it guards against errors.
    RootFilter,
}

/// A filter or join condition.
#[derive(Debug)]
pub struct Predicate {
    /// The expression; taken out when it becomes part of the new plan.
    pub expression: Option<Expression>,
    pub source: PredicateSource,
    pub join_type: JoinType,
    /// The join it is a condition of.
    pub operator: Option<usize>,
    /// The relations that must be joined before it can be applied.
    pub set: SetId,
    /// Of a comparison that can connect two sets of relations, these sets.
    pub sides: Option<[SetId; 2]>,
    /// The type of the comparison, if it is one.
    pub comparison: Option<ExpressionType>,
    /// The columns whose statistics describe the sides.
    pub columns: [Option<RelationColumn>; 2],
    /// The columns the sides are equal to, of a comparison of (losslessly cast) columns.
    pub key: Option<[RelationColumn; 2]>,
    /// The class of columns an inner equality makes equal.
    pub equality_class: Option<usize>,
    /// Of an equality of a LEFT join, the group of its columns the join makes equal.
    pub left_equality_group: Option<usize>,
    /// Of an equality of a LEFT join, the two relations if several columns connect them.
    pub composite_pair: Option<SetId>,
}

/// Whether the comparison holds for equal values only.
pub const fn is_equality(comparison: Option<ExpressionType>) -> bool {
    matches!(
        comparison,
        Some(ExpressionType::CompareEqual | ExpressionType::CompareNotDistinctFrom)
    )
}

impl Predicate {
    pub fn new(expression: Expression, source: PredicateSource, join_type: JoinType, set: SetId) -> Self {
        Self {
            comparison: matches!(expression.kind, ExpressionKind::Comparison(_))
                .then_some(expression.expression_type),
            expression: Some(expression),
            source,
            join_type,
            operator: None,
            set,
            sides: None,
            columns: [None; 2],
            key: None,
            equality_class: None,
            left_equality_group: None,
            composite_pair: None,
        }
    }

    pub fn is_inner(&self) -> bool {
        self.join_type == JoinType::Inner
    }

    /// The sets it connects, unless both sides refer to the same relations.
    pub fn endpoints(&self) -> Option<[SetId; 2]> {
        self.sides.filter(|[left, right]| left != right)
    }

    /// Whether it makes columns equal in every row (`CanBuildEqualityClosure`).
    pub fn builds_equality_class(&self) -> bool {
        self.is_inner() && is_equality(self.comparison) && self.key.is_some() && self.endpoints().is_some()
    }

    /// Whether the domains of its own columns determine its selectivity
    /// (`CanBuildSelectivityDomain`).
    pub fn has_own_domain(&self) -> bool {
        self.endpoints().is_some()
            && self.columns.iter().any(Option::is_some)
            && !self.builds_equality_class()
    }

    /// Whether it is a filter or condition of an inner join of which nothing is known, so
    /// that it is assumed to have the default selectivity (`IsResidualFilter`).
    pub fn is_residual(&self) -> bool {
        self.is_inner()
            && match self.source {
                PredicateSource::Comparison => false,
                PredicateSource::Filter => self
                    .expression
                    .as_ref()
                    .is_some_and(|expression| expression.expression_type == ExpressionType::ConjunctionOr),
                _ => true,
            }
    }

    /// Whether it is a comparison that keeps most pairs of rows (`IsSelectivityComparison`).
    pub fn is_unselective(&self) -> bool {
        matches!(self.join_type, JoinType::Inner | JoinType::Left)
            && self.comparison.is_some()
            && !is_equality(self.comparison)
    }
}

/// The column an expression is equal to, through casts that keep values distinct (DuckDB's
/// `JoinOrderUtil::GetEquivalenceBinding`).
pub fn equal_column(expression: &Expression) -> Option<ColumnBinding> {
    match &expression.kind {
        ExpressionKind::ColumnRef(column) => Some(column.binding),
        ExpressionKind::Cast(cast)
            if !cast.try_cast && cast_is_invertible(&cast.child.return_type, &expression.return_type) =>
        {
            equal_column(&cast.child)
        }
        _ => None,
    }
}
