//! DuckDB 2.0.1's `ListComprehensionRewriteRule`. Filter the input before
//! computing the result when neither its position nor volatility forbids it.

use std::sync::Arc;

use roastedduck_common::Result;
use roastedduck_function::ListLambdaBindData;
use roastedduck_planner::expression::BoundFunctionExpression;
use roastedduck_planner::function_binder::add_cast_to_type;
use roastedduck_planner::{Expression, ExpressionKind};
use roastedduck_types::LogicalType;

use super::RuleOutcome;
use crate::expression_rewriter::RuleContext;

fn function(expr: &Expression) -> Option<&BoundFunctionExpression> {
    match &expr.kind {
        ExpressionKind::Function(call) => Some(call),
        _ => None,
    }
}

fn lambda(call: &BoundFunctionExpression) -> Option<(&Expression, bool)> {
    let bind = call
        .bind_info
        .as_ref()?
        .as_any()
        .downcast_ref::<ListLambdaBindData>()?;
    Some((call.lambda.as_deref()?, bind.has_index))
}

fn transform(expr: &Expression) -> Option<&BoundFunctionExpression> {
    let call = function(expr)?;
    matches!(
        &*call.function.name,
        b"list_transform" | b"list_apply" | b"array_transform" | b"array_apply" | b"apply"
    )
    .then_some(call)
}

/// A projection of a field of the current element, optionally coerced to
/// BOOLEAN by `list_filter`. `TRY_CAST` has different failure semantics.
fn projects(expr: &Expression, field: &[u8], allow_cast: bool) -> bool {
    let base = match &expr.kind {
        ExpressionKind::Cast(cast)
            if allow_cast && !cast.try_cast && expr.return_type == LogicalType::BOOLEAN =>
        {
            &cast.child
        }
        _ => expr,
    };
    let Some(extract) = function(base) else {
        return false;
    };
    let [element, key] = extract.children.as_slice() else {
        return false;
    };
    &*extract.function.name == b"struct_extract"
        && matches!(&element.kind, ExpressionKind::Reference(reference) if reference.index == 0)
        && key.as_constant().and_then(roastedduck_types::Value::as_bytes) == Some(field)
}

struct Comprehension<'a> {
    root: &'a BoundFunctionExpression,
    filter: &'a BoundFunctionExpression,
    input: &'a [Expression],
    predicate: &'a Expression,
    result: &'a Expression,
    indexed: bool,
}

fn match_comprehension(expr: &Expression) -> Option<Comprehension<'_>> {
    let root = transform(expr)?;
    let filter = function(root.children.first()?)?;
    if !matches!(
        &*filter.function.name,
        b"list_filter" | b"array_filter" | b"filter"
    ) || !projects(lambda(root)?.0, b"result", false)
        || !projects(lambda(filter)?.0, b"filter", true)
    {
        return None;
    }
    let inner = transform(filter.children.first()?)?;
    let (body, indexed) = lambda(inner)?;
    let pack = function(body)?;
    if &*pack.function.name != b"struct_pack" || inner.children.is_empty() {
        return None;
    }
    let find = |field: &[u8]| pack.children.iter().find(|expr| expr.alias.as_bytes() == field);
    let predicate = find(b"filter")?;
    let result = find(b"result")?;
    if result.is_volatile()
        || (indexed
            && result.any(
                &|expr| matches!(&expr.kind, ExpressionKind::Reference(reference) if reference.index == 0),
            ))
    {
        return None;
    }
    Some(Comprehension {
        root,
        filter,
        input: &inner.children,
        predicate,
        result,
        indexed,
    })
}

fn remove_index_slot(expr: &mut Expression) {
    if let ExpressionKind::Reference(reference) = &mut expr.kind {
        reference.index -= 1;
    }
    expr.for_each_child_mut(remove_index_slot);
}

/// The Rust binder stores the body separately. Positional children consist
/// of the source list followed by outer parameters and captured columns.
fn list_call(
    call: &BoundFunctionExpression,
    children: Vec<Expression>,
    body: Expression,
    return_type: LogicalType,
    has_index: bool,
) -> Expression {
    let client = call
        .bind_info
        .as_ref()
        .and_then(|data| data.as_any().downcast_ref::<ListLambdaBindData>())
        .and_then(|data| data.client.clone());
    let mut function = call.function.clone();
    function.arguments[0] = children[0].return_type.clone();
    function.return_type = return_type.clone();
    let bind = ListLambdaBindData {
        return_type,
        has_lambda: true,
        has_index,
        has_initial: false,
        client,
    };
    let mut result = Expression::function(function, children, Some(Arc::new(bind)), call.is_operator);
    if let ExpressionKind::Function(f) = &mut result.kind {
        f.lambda = Some(Box::new(body));
    }
    result
}

pub fn rewrite(context: &RuleContext<'_>, expr: &mut Expression, _: bool) -> Result<RuleOutcome> {
    let Some(m) = match_comprehension(expr) else {
        return Ok(RuleOutcome::Unchanged);
    };
    let predicate = add_cast_to_type(context.client, m.predicate.clone(), &LogicalType::BOOLEAN, false)?;
    let filter = list_call(
        m.filter,
        m.input.to_vec(),
        predicate,
        m.input[0].return_type.clone(),
        m.indexed,
    );
    let mut body = m.result.clone();
    if m.indexed {
        remove_index_slot(&mut body);
    }
    let mut children = vec![filter];
    children.extend_from_slice(&m.input[1..]);
    Ok(RuleOutcome::Replaced(list_call(
        m.root,
        children,
        body,
        expr.return_type.clone(),
        false,
    )))
}
