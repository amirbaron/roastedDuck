//! The query levels a name, an aggregate or a group can belong to (DuckDB's
//! `scope_resolution.cpp`): a level is located by resolving names against it, without binding, so
//! that an expression is only ever bound at the level that owns it.

use roastedduck_ast::{ParsedExpression, ParsedExpressionKind as Kind, lambda_parameters};
use roastedduck_common::{ByteString, Error, Result};

use super::{BindError, BindResult, ExpressionBinder, for_each_child, is_potential_alias};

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
    columns: &mut Vec<ParsedExpression>,
) -> Result<()> {
    match &mut expr.kind {
        Kind::Subquery(_) | Kind::Bound(_) => return Ok(()),
        Kind::ColumnRef(column) => {
            let names = &column.column_names;
            if !matches!(names.as_slice(), [name] if parameters.iter().any(|p| p.eq_ignore_ascii_case(name)))
            {
                columns.push(expr.clone());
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

/// The outcome of resolving a column name against one query level, without binding it (DuckDB's
/// `ColumnResolution`).
enum Resolution {
    /// The level reads the name as this qualified expression.
    Qualified(ParsedExpression),
    /// The name is a select-list alias or a group alias of the level, which qualification cannot
    /// express.
    Claimed,
    NotFound(BindError),
}

/// One step of DuckDB's `ExpressionBinder::ResolveColumn`: `reference` against the level of
/// `binder` alone.
fn resolve_column<B: ExpressionBinder + ?Sized>(
    binder: &B,
    reference: &ParsedExpression,
) -> Result<Resolution> {
    let Kind::ColumnRef(column) = &reference.kind else {
        return Err(Error::internal("expected a column reference"));
    };
    let names = &column.column_names;
    if is_potential_alias(names) && binder.does_column_alias_exist(names) {
        return Ok(Resolution::Claimed);
    }
    let error = match binder.qualify_column_name(names, reference.location())? {
        Ok(qualified) => return Ok(Resolution::Qualified(qualified)),
        Err(error) => error,
    };
    Ok(if binder.matches_group(reference)? {
        Resolution::Claimed
    } else {
        Resolution::NotFound(error)
    })
}

/// Whether any of the column references resolves at the level of `binder`.
fn resolves<B: ExpressionBinder + ?Sized>(binder: &B, columns: &[ParsedExpression]) -> Result<bool> {
    for column in columns {
        if !matches!(resolve_column(binder, column)?, Resolution::NotFound(_)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Binds the column reference `expr`, which this level does not have, at the nearest enclosing
/// level that does (DuckDB's `BindInEnclosingScope`). A level that resolves the name but cannot
/// bind it is passed over. `expr` is left as it was.
pub(crate) fn bind_in_enclosing_scope<B: ExpressionBinder + ?Sized>(
    binder: &mut B,
    expr: &ParsedExpression,
    depth: u64,
    local_error: BindError,
) -> Result<BindResult> {
    let mut bind_error = local_error;
    // the errors of the levels without the name since the last one that has it
    let mut not_found: Option<BindError> = None;
    let mut level = depth;
    let mut outer = binder.outer();
    while let Some(scope) = outer {
        if let Some(owner) = scope.expression_binder() {
            level += 1;
            let attempt = match resolve_column(owner, expr)? {
                Resolution::Qualified(qualified) => Some(qualified),
                Resolution::Claimed => Some(expr.clone()),
                Resolution::NotFound(error) => {
                    not_found = Some(match not_found {
                        Some(previous) => previous.combine(error),
                        None => error,
                    });
                    None
                }
            };
            if let Some(mut attempt) = attempt {
                not_found = None;
                match owner.bind_expression(&mut attempt, level, false)? {
                    BindResult::Bound(bound) => {
                        binder.binder().extract_correlated_expressions(&bound);
                        return Ok(bound.into());
                    }
                    BindResult::Unbound(error) => bind_error = bind_error.combine(error),
                }
            }
        }
        outer = scope.parts().1;
    }
    if let Some(error) = not_found {
        bind_error = bind_error.combine(error);
    }
    Ok(BindResult::Unbound(bind_error.with_location(expr.location())))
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
    if columns.is_empty() || resolves(binder, &columns)? {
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
    // Report the innermost owner's error: that is the level the arguments name.
    match first_error {
        Some(error) => Ok(BindResult::Unbound(error)),
        None => binder.bind_aggregate(expr, functions, depth),
    }
}

/// `GROUPING(...)` reports on the groups of the nearest level that groups by all of its arguments
/// (DuckDB's `ResolveOuterGroup` and `BindGroupingInEnclosingScope`).
pub(crate) fn bind_grouping<B: ExpressionBinder + ?Sized>(
    binder: &mut B,
    expr: &mut ParsedExpression,
    depth: u64,
) -> Result<BindResult> {
    let Kind::Operator(operator) = &expr.kind else {
        return Err(Error::internal("expected GROUPING"));
    };
    let children = operator.children.clone();
    if binder.outer().is_none() || matches_all_groups(binder, &children)? {
        return binder.bind_grouping_function(expr, depth);
    }
    let mut first_error = None;
    let mut level = depth;
    let mut outer = binder.outer();
    while let Some(scope) = outer {
        if let Some(owner) = scope.expression_binder() {
            level += 1;
            if matches_all_groups(owner, &children)? {
                match owner.bind_grouping_function(&mut expr.clone(), level)? {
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
    match first_error {
        Some(error) => Ok(BindResult::Unbound(error)),
        None => binder.bind_grouping_function(expr, depth),
    }
}

fn matches_all_groups<B: ExpressionBinder + ?Sized>(
    binder: &B,
    expressions: &[ParsedExpression],
) -> Result<bool> {
    for expression in expressions {
        if !binder.matches_group(expression)? {
            return Ok(false);
        }
    }
    Ok(true)
}
