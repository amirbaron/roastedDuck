//! `1 - array_cosine_similarity(a, b)` is `array_cosine_distance(a, b)`
//! (`HNSWExprOptimizer`).

use roastedduck_common::Result;
use roastedduck_optimizer::{Optimizer, OptimizerRule};
use roastedduck_planner::{Expression, ExpressionKind, LogicalOperator};
use roastedduck_types::LogicalType;

#[derive(Debug)]
pub(super) struct ExpressionRule;

impl OptimizerRule for ExpressionRule {
    fn name(&self) -> &'static str {
        "vss.expression"
    }

    fn post_optimize(&self, optimizer: &mut Optimizer, mut plan: LogicalOperator) -> Result<LogicalOperator> {
        rewrite_plan(optimizer, &mut plan)?;
        Ok(plan)
    }
}

fn rewrite_plan(optimizer: &Optimizer, plan: &mut LogicalOperator) -> Result<()> {
    plan.try_for_each_expression_mut(|expression| rewrite(optimizer, expression))?;
    plan.children
        .iter_mut()
        .try_for_each(|child| rewrite_plan(optimizer, child))
}

fn rewrite(optimizer: &Optimizer, expression: &mut Expression) -> Result<()> {
    expression.try_for_each_child_mut(|child| rewrite(optimizer, child))?;
    let ExpressionKind::Function(subtraction) = &expression.kind else {
        return Ok(());
    };
    let [one, similarity] = subtraction.children.as_slice() else {
        return Ok(());
    };
    let (ExpressionKind::Constant(one), ExpressionKind::Function(similarity)) = (&one.kind, &similarity.kind)
    else {
        return Ok(());
    };
    if subtraction.function.name.as_bytes() != b"-"
        || expression.return_type != LogicalType::FLOAT
        || one.value.as_f32() != Some(1.0)
        || similarity.function.name.as_bytes() != b"array_cosine_similarity"
        || similarity.children.len() != 2
    {
        return Ok(());
    }
    let mut distance =
        optimizer.bind_scalar_function("array_cosine_distance", similarity.children.clone())?;
    distance.alias.clone_from(&expression.alias);
    *expression = distance;
    Ok(())
}
