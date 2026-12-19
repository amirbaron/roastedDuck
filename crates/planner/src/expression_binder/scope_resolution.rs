//! Locate the query level that owns an expression before binding its children.
//! A partially bound child would change the key used to look up a GROUP BY.

use roastedduck_ast::{ParsedExpression, ParsedExpressionKind as Kind, lambda_parameters};
use roastedduck_common::{ByteString, Result};

use super::{BindResult, ExpressionBinder, for_each_child, is_potential_alias};

pub(crate) fn can_match_group(expr: &ParsedExpression) -> bool {
    matches!(
        expr.kind,
        Kind::Between(_)
            | Kind::Case(_)
            | Kind::Cast(_)
            | Kind::Collate(_)
            | Kind::Comparison(_)
            | Kind::Conjunction(_)
            | Kind::Function(_)
            | Kind::Operator(_)
    )
}

/// Collect references that can determine the owner of this expression.
/// A nested query has its own scopes. Lambda parameters hide bare names
/// but cannot hide a qualified column such as t.x.
fn collect_columns(
    expr: &mut ParsedExpression,
    parameters: &mut Vec<ByteString>,
    columns: &mut Vec<Vec<ByteString>>,
) -> Result<()> {
    match &mut expr.kind {
        Kind::Subquery(_) | Kind::Bound(_) => return Ok(()),
        Kind::ColumnRef(column) => {
            let names = &column.column_names;
            if !matches!(names.as_slice(), [name] if parameters.iter().any(|p| p.eq_ignore_ascii_case(name)))
            {
                columns.push(names.clone());
            }
            return Ok(());
        }
        Kind::Lambda(lambda) => {
            if let Some(args) = lambda_parameters(lambda) {
                let start = parameters.len();
                parameters.extend(args.iter().map(|arg| arg.name()));
                collect_columns(&mut lambda.expr, parameters, columns)?;
                parameters.truncate(start);
                return Ok(());
            }
        }
        _ => {}
    }
    roastedduck_common::stack::grow(|| {
        for_each_child(expr, &mut |child| collect_columns(child, parameters, columns))
    })
}

fn resolves<B: ExpressionBinder + ?Sized>(binder: &B, columns: &[Vec<ByteString>]) -> Result<bool> {
    for names in columns {
        if (is_potential_alias(names) && binder.does_column_alias_exist(names))
            || binder.qualify_column_name(names, None)?.is_ok()
            || binder.is_group_alias(names)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn has_outer_groups<B: ExpressionBinder + ?Sized>(binder: &mut B) -> bool {
    let mut outer = binder.outer();
    while let Some(scope) = outer {
        if scope
            .expression_binder()
            .is_some_and(|level| level.has_compound_groups())
        {
            return true;
        }
        outer = scope.parts().1;
    }
    false
}

/// The first scope resolving any column owns the expression. Only that
/// scope can supply a group, even if a more distant group also matches.
pub(crate) fn bind_outer_group<B: ExpressionBinder + ?Sized>(
    binder: &mut B,
    expr: &mut ParsedExpression,
    depth: u64,
) -> Result<Option<BindResult>> {
    if !can_match_group(expr) || !has_outer_groups(binder) {
        return Ok(None);
    }
    let mut columns = Vec::new();
    collect_columns(expr, &mut Vec::new(), &mut columns)?;
    if columns.is_empty() || resolves(binder, &columns)? {
        return Ok(None);
    }
    let mut level = depth;
    let mut outer = binder.outer();
    while let Some(scope) = outer {
        if let Some(owner) = scope.expression_binder() {
            level += 1;
            if resolves(owner, &columns)? {
                let result = owner.bind_group_reference(expr, level)?;
                if let Some(BindResult::Bound(bound)) = &result {
                    binder.binder().extract_correlated_expressions(bound);
                }
                return Ok(result);
            }
        }
        outer = scope.parts().1;
    }
    Ok(None)
}

/// Aggregate arguments, FILTER and ORDER BY decide which query evaluates
/// the aggregate. A constant-only aggregate stays where it was written.
pub(crate) fn bind_aggregate<B: ExpressionBinder + ?Sized>(
    binder: &mut B,
    expr: &mut ParsedExpression,
    functions: &roastedduck_function::AggregateFunctionSet,
    depth: u64,
) -> Result<BindResult> {
    if binder.outer().is_none() {
        return binder.bind_aggregate(expr, functions, depth);
    }
    let mut columns = Vec::new();
    collect_columns(expr, &mut Vec::new(), &mut columns)?;
    if columns.is_empty() {
        // A rejected aggregate with no outside references cannot become
        // legal by retrying it at the next query level.
        return match binder.bind_aggregate(expr, functions, depth)? {
            BindResult::Unbound(error) => Err(error.error),
            result @ BindResult::Bound(_) => Ok(result),
        };
    }
    if resolves(binder, &columns)? {
        return binder.bind_aggregate(expr, functions, depth);
    }
    let mut first_error = None;
    let mut level = depth;
    let mut outer = binder.outer();
    while let Some(scope) = outer {
        if let Some(owner) = scope.expression_binder() {
            level += 1;
            if resolves(owner, &columns)? {
                // Each candidate binds a fresh copy because the previous
                // attempt may have replaced only part of the expression.
                match owner.bind_expression(&mut expr.clone(), level, false)? {
                    BindResult::Bound(bound) => {
                        binder.binder().extract_correlated_expressions(&bound);
                        return Ok(bound.into());
                    }
                    BindResult::Unbound(error) => {
                        first_error.get_or_insert(error);
                    }
                }
            }
        }
        outer = scope.parts().1;
    }
    if let Some(error) = first_error {
        return Err(error.error);
    }
    // The normal missing-column path combines candidates from all levels.
    binder.bind_aggregate(expr, functions, depth)
}
