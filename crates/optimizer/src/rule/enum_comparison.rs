//! Comparing two ENUMs through VARCHAR casts (DuckDB's `EnumComparisonRule`): enums
//! without common members never compare equal, and in a filter the cast to VARCHAR
//! becomes a cast of one enum to the other.

use roastedduck_ast::ExpressionType;
use roastedduck_common::Result;
use roastedduck_planner::{Expression, ExpressionKind, LogicalOperatorType};
use roastedduck_types::{LogicalType, LogicalTypeId, TypeInfo, Value};

use super::RuleOutcome;
use crate::expression_rewriter::RuleContext;
use crate::expression_util::constant_or_null;

/// The members of an ENUM type.
fn enum_values(ty: &LogicalType) -> &[roastedduck_common::ByteString] {
    match ty.info() {
        Some(TypeInfo::Enum(info)) => &info.values,
        _ => &[],
    }
}

/// Whether the two enums share a member (DuckDB's `AreMatchesPossible`).
fn are_matches_possible(left: &LogicalType, right: &LogicalType) -> bool {
    let (left, right) = (enum_values(left), enum_values(right));
    let (small, big) = if left.len() < right.len() {
        (left, right)
    } else {
        (right, left)
    };
    small.iter().any(|value| big.contains(value))
}

/// The child of a VARCHAR cast of an ENUM.
fn enum_cast_child(expression: &Expression) -> Option<&Expression> {
    match &expression.kind {
        ExpressionKind::Cast(cast)
            if expression.return_type.id() == LogicalTypeId::Varchar
                && cast.child.return_type.id() == LogicalTypeId::Enum =>
        {
            Some(&cast.child)
        }
        _ => None,
    }
}

pub fn enum_comparison(
    context: &RuleContext<'_>,
    expression: &mut Expression,
    is_root: bool,
) -> Result<RuleOutcome> {
    if expression.expression_type != ExpressionType::CompareEqual {
        return Ok(RuleOutcome::Unchanged);
    }
    let ExpressionKind::Comparison(comparison) = &expression.kind else {
        return Ok(RuleOutcome::Unchanged);
    };
    let (Some(left), Some(right)) = (
        enum_cast_child(&comparison.left),
        enum_cast_child(&comparison.right),
    ) else {
        return Ok(RuleOutcome::Unchanged);
    };
    if !are_matches_possible(&left.return_type, &right.return_type) {
        return Ok(RuleOutcome::Replaced(constant_or_null(
            context.client,
            vec![comparison.left.clone(), comparison.right.clone()],
            Value::boolean(false),
        )?));
    }
    if !is_root || context.op_type != LogicalOperatorType::LogicalFilter {
        return Ok(RuleOutcome::Unchanged);
    }
    let cast_left = roastedduck_planner::function_binder::add_cast_to_type(
        context.client,
        left.clone(),
        &right.return_type,
        true,
    )?;
    Ok(RuleOutcome::Replaced(Expression::comparison(
        ExpressionType::CompareEqual,
        cast_left,
        right.clone(),
    )))
}

/// DuckDB's `InEnumSimplificationRule`. A constant outside the probe's domain
/// cannot match. NULL still matters when the list does not cover the domain.
pub fn in_enum_simplification(
    context: &RuleContext<'_>,
    expression: &mut Expression,
    _: bool,
) -> Result<RuleOutcome> {
    let positive = match expression.expression_type {
        ExpressionType::CompareIn => true,
        ExpressionType::CompareNotIn => false,
        _ => return Ok(RuleOutcome::Unchanged),
    };
    let ExpressionKind::Operator(op) = &mut expression.kind else {
        return Ok(RuleOutcome::Unchanged);
    };
    let Some((probe, candidates)) = op.children.split_first() else {
        return Ok(RuleOutcome::Unchanged);
    };
    let probe = enum_cast_child(probe).unwrap_or(probe);
    let ty = &probe.return_type;
    let Some(labels) = ty.enum_values() else {
        return Ok(RuleOutcome::Unchanged);
    };
    if candidates.iter().any(|child| child.as_constant().is_none()) {
        return Ok(RuleOutcome::Unchanged);
    }
    let domain: std::collections::HashMap<_, _> = labels
        .iter()
        .enumerate()
        .map(|(index, label)| (label.as_bytes(), index as u32))
        .collect();
    let mut matched = std::collections::HashSet::new();
    let mut children = Vec::with_capacity(op.children.len());
    children.push(probe.clone());
    for candidate in candidates {
        let Some(value) = candidate.as_constant() else {
            return Ok(RuleOutcome::Unchanged);
        };
        if value.is_null() {
            children.push(Expression::constant(Value::null(ty.clone())));
        } else if matches!(
            value.logical_type().id(),
            LogicalTypeId::Varchar | LogicalTypeId::Enum
        ) {
            if let Some(&index) = domain.get(value.to_varchar_bytes()?.as_bytes()) {
                matched.insert(index);
                children.push(Expression::constant(Value::enum_value(ty.clone(), index)));
            }
        } else {
            return Ok(RuleOutcome::Unchanged);
        }
    }
    let all = matched.len() == labels.len();
    if all || children.len() == 1 {
        return Ok(RuleOutcome::Replaced(constant_or_null(
            context.client,
            vec![children.swap_remove(0)],
            Value::boolean(positive == all),
        )?));
    }
    // Like DuckDB, rewrite in place without scheduling a second pass on typed constants.
    op.children = children;
    Ok(RuleOutcome::Unchanged)
}

/// DuckDB's `EnumCompareSimplificationRule`. Only equality comparisons can use
/// dictionary positions, since the ENUM declaration order need not be lexical.
pub fn enum_compare_simplification(
    context: &RuleContext<'_>,
    expression: &mut Expression,
    _: bool,
) -> Result<RuleOutcome> {
    use ExpressionType as E;
    let (negative, distinct) = match expression.expression_type {
        E::CompareEqual => (false, false),
        E::CompareNotequal => (true, false),
        E::CompareDistinctFrom => (true, true),
        E::CompareNotDistinctFrom => (false, true),
        _ => return Ok(RuleOutcome::Unchanged),
    };
    let ExpressionKind::Comparison(cmp) = &mut expression.kind else {
        return Ok(RuleOutcome::Unchanged);
    };
    let (cast, literal) = if cmp.left.as_constant().is_some() {
        (&mut cmp.right, &mut cmp.left)
    } else {
        (&mut cmp.left, &mut cmp.right)
    };
    let (Some(probe), Some(value)) = (enum_cast_child(cast), literal.as_constant()) else {
        return Ok(RuleOutcome::Unchanged);
    };
    if value.logical_type().id() != LogicalTypeId::Varchar {
        return Ok(RuleOutcome::Unchanged);
    }
    let ty = &probe.return_type;
    let constant = if value.is_null() {
        Value::null(ty.clone())
    } else if let Some(index) = enum_values(ty)
        .iter()
        .position(|label| Some(label.as_bytes()) == value.as_bytes())
    {
        Value::enum_value(ty.clone(), index as u32)
    } else {
        let result = Value::boolean(negative);
        return Ok(RuleOutcome::Replaced(if distinct {
            Expression::constant(result)
        } else {
            constant_or_null(context.client, vec![probe.clone()], result)?
        }));
    };
    *cast = probe.clone();
    *literal = Expression::constant(constant);
    Ok(RuleOutcome::Unchanged)
}
