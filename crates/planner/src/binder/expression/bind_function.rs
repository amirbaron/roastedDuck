//! Function calls (DuckDB's `bind_function_expression.cpp`).

use roastedduck_ast::{
    ExpressionClass, ExpressionType, ParsedExpression, ParsedExpressionKind, lambda_parameters,
};
use roastedduck_catalog::EntryKind;
use roastedduck_common::{Error, Result};
use roastedduck_function::{BindLambda, LambdaInput, ScalarFunctionSet};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

use crate::binder::Binding;
use crate::expression::{BoundLambdaExpression, Expression, ExpressionKind};
use crate::expression_binder::{
    BindResult, ExpressionBinder, bind_and_qualify_function, is_bound, is_lambda_function, peek_bound,
    take_bound,
};
use crate::function_binder::{FunctionBinder, add_cast_to_type};

/// DuckDB's `BindExpression(FunctionExpression &)`: resolves the function in the catalog
/// and binds it as a scalar function, aggregate or macro.
pub fn bind_function_expression<B: ExpressionBinder + ?Sized>(
    binder: &mut B,
    expr: &mut ParsedExpression,
    depth: u64,
) -> Result<BindResult> {
    let location = expr.location();
    let ParsedExpressionKind::Function(function) = &mut expr.kind else {
        return Err(Error::internal("expected a function call"));
    };
    let lookup = bind_and_qualify_function(&*binder, function, location, true)?
        .ok_or_else(|| Error::internal("function lookup returned nothing"))?;
    let entry = lookup.entry;
    let takes_modifiers = matches!(
        entry.kind,
        EntryKind::AggregateFunction(_) | EntryKind::WindowFunction(_)
    );
    if !takes_modifiers
        && (function.distinct || function.filter.is_some() || !function.order_bys.orders.is_empty())
    {
        return Err(Error::invalid_input(roastedduck_common::byte_format!(
            "Function \"{}\" is a {}. \"DISTINCT\", \"FILTER\", and \"ORDER BY\" are only applicable to window \
             and aggregate functions.",
            function.function_name().clone(),
            entry.catalog_type().display_name()
        )));
    }
    match &entry.kind {
        EntryKind::ScalarFunction(functions) => {
            if is_lambda_function(function) {
                if let Some(message) = binder.lambda_function_error() {
                    return Ok(BindResult::Unbound(crate::expression_binder::unsupported(expr, message)));
                }
                let functions = functions.clone();
                return try_bind_lambda_or_json(binder, expr, &functions, depth);
            }
            let functions = functions.clone();
            bind_scalar_function(binder, expr, &functions, depth, location)
        }
        EntryKind::AggregateFunction(_) if binder.state_ref().inside_try => Err(Error::binder(
            "aggregates are not allowed inside the TRY expression",
        )),
        EntryKind::AggregateFunction(functions) => {
            let functions = functions.clone();
            crate::expression_binder::scope_resolution::bind_aggregate(binder, expr, &functions, depth)
        }
        EntryKind::WindowFunction(_) => {
            let message = binder.unsupported_window_message();
            super::bind_unsupported_expression(binder, expr, depth, &message)
        }
        EntryKind::Macro(macro_entry) => {
            if !entry.internal {
                binder.binder_ref().register_database_read();
            }
            // Expanding the macro copies, walks, binds and drops its body, as deep as the
            // body nests: on a stack that fits it.
            roastedduck_common::stack::grow_to(macro_entry.depth.stack_size(), || {
                let macros = macro_entry.macros.clone();
                super::bind_macro::bind_macro(binder, expr, entry.name(), &macros, depth)
            })
        }
        _ => Err(Error::not_implemented(format!(
            "binding calls to {}",
            entry.catalog_type().display_name()
        ))),
    }
}

/// Syntax lowered to an operator must resolve to a scalar implementation.
/// An identically named macro in the search path cannot replace it.
pub(super) fn bind_operator_as_function<B: ExpressionBinder + ?Sized>(
    binder: &mut B,
    expr: &mut ParsedExpression,
    depth: u64,
) -> Result<BindResult> {
    if binder.binder_ref().binding_mode().extracts_names() {
        return Ok(Expression::constant(Value::null(LogicalType::SQLNULL)).into());
    }
    let location = expr.location();
    let ParsedExpressionKind::Function(function) = &mut expr.kind else {
        return Err(Error::internal("expected an operator function"));
    };
    let lookup = bind_and_qualify_function(&*binder, function, location, true)?
        .ok_or_else(|| Error::internal("operator function lookup returned nothing"))?;
    let EntryKind::ScalarFunction(functions) = &lookup.entry.kind else {
        return Err(Error::binder(roastedduck_common::byte_format!(
            "{} is not a scalar function",
            function.function_name()
        ))
        .with_location(location));
    };
    bind_scalar_function(binder, expr, functions, depth, location)
}

/// DuckDB's `ExpressionBinder::BindFunction`.
fn bind_scalar_function<B: ExpressionBinder + ?Sized>(
    binder: &mut B,
    expr: &mut ParsedExpression,
    functions: &ScalarFunctionSet,
    depth: u64,
    location: roastedduck_common::QueryLocation,
) -> Result<BindResult> {
    let ParsedExpressionKind::Function(function) = &mut expr.kind else {
        return Err(Error::internal("expected a function call"));
    };
    let mut error = None;
    for child in function.children_mut() {
        binder.bind_child(child, depth, &mut error)?;
    }
    if let Some(error) = error {
        return Ok(BindResult::Unbound(error));
    }
    if binder.binder_ref().binding_mode().extracts_names() {
        return Ok(Expression::constant(Value::null(LogicalType::SQLNULL)).into());
    }
    let mut children: Vec<Expression> = Vec::with_capacity(function.arguments.len());
    for argument in &mut function.arguments {
        let mut child = take_bound(&mut argument.expression)?;
        // a named argument aliases its bound expression (alias-capturing functions such as
        // struct_pack read the names from the aliases)
        if !argument.name.is_empty() {
            child.alias.clone_from(&argument.name);
        }
        children.push(child);
    }
    let context = binder.binder_ref().context.clone();
    if let Some(comparison_type) = comparison_function_type(functions)
        && children.len() == 2
    {
        return bind_comparison_call(&context, comparison_type, children, location);
    }
    let resolver = FunctionBinder::new(&context);
    let names: Vec<_> = function.arguments.iter().map(|argument| argument.name.clone()).collect();
    let result = if function.is_legacy_function_call && names.iter().any(|name| !name.is_empty()) {
        // An old view passes every argument by position. A call that does not bind like that
        // may use names the function declares, such as those of `**kwargs`.
        match resolver.bind_scalar_function(functions, children.clone(), function.is_operator)? {
            Ok(bound) => Ok(bound),
            Err(error) => resolver
                .bind_scalar_call(functions, children, names, function.is_operator)?
                .map_err(|_| error),
        }
    } else {
        resolver.bind_scalar_call(functions, children, names, function.is_operator)?
    };
    let mut bound = result.map_err(|error| {
        error
            .error
            .with_location(location)
    })?;
    if let crate::expression::ExpressionKind::Function(bound_function) = &mut bound.kind {
        if bound_function.function.stability == roastedduck_function::Stability::ConsistentWithinQuery
            || bound_function.bind_info.as_deref().is_some_and(roastedduck_function::FunctionData::requires_rebind)
        {
            binder.binder_ref().set_always_require_rebind();
        }
        if bound_function
            .bind_info
            .as_deref()
            .is_some_and(roastedduck_function::FunctionData::reads_database)
        {
            binder.binder_ref().register_database_read();
        }
        // `get_modified_databases`: e.g. `nextval` writes to the sequence's database.
        if let Some(database) = bound_function
            .bind_info
            .as_deref()
            .and_then(roastedduck_function::FunctionData::modified_database)
        {
            binder.binder_ref().with_properties(|properties| {
                if !properties
                    .modified_databases
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(&database))
                {
                    properties.modified_databases.push(database);
                }
            });
        }
    }
    Ok(bound.into())
}

/// The comparison a built-in comparison function (`"="`, `"<"`, ..., DuckDB 2.0.1's
/// `OperatorEqualFun` and friends, `(ANY, ANY) -> BOOLEAN`) performs.
fn comparison_function_type(functions: &ScalarFunctionSet) -> Option<ExpressionType> {
    let builtin = functions.functions.len() == 1
        && functions.functions[0].arguments == [LogicalType::ANY, LogicalType::ANY]
        && functions.functions[0].return_type == LogicalType::BOOLEAN;
    if !builtin {
        return None;
    }
    Some(match functions.name.as_bytes() {
        b"=" => ExpressionType::CompareEqual,
        b"!=" => ExpressionType::CompareNotequal,
        b"<" => ExpressionType::CompareLessthan,
        b"<=" => ExpressionType::CompareLessthanorequalto,
        b">" => ExpressionType::CompareGreaterthan,
        b">=" => ExpressionType::CompareGreaterthanorequalto,
        b"IS DISTINCT FROM" => ExpressionType::CompareDistinctFrom,
        b"IS NOT DISTINCT FROM" => ExpressionType::CompareNotDistinctFrom,
        _ => return None,
    })
}

/// DuckDB 2.0.1's `ComparisonBind` for a call of a comparison function: the arguments are
/// cast to the comparison's common type (with its collation), like the operator.
fn bind_comparison_call(
    context: &std::sync::Arc<crate::ClientContext>,
    comparison_type: ExpressionType,
    children: Vec<Expression>,
    location: roastedduck_common::QueryLocation,
) -> Result<BindResult> {
    let [left, right]: [Expression; 2] = children
        .try_into()
        .map_err(|_| Error::internal("comparison call without two arguments"))?;
    let left_type = crate::expression_binder::expression_return_type(&left);
    let right_type = crate::expression_binder::expression_return_type(&right);
    let Some(input_type) =
        crate::function_binder::try_bind_comparison(context, &left_type, &right_type, comparison_type)?
    else {
        return Err(Error::binder(format!(
            "Cannot compare values of type {left_type} and type {right_type} - an explicit cast is required"
        ))
        .with_location(location));
    };
    let try_cast = input_type.id() == LogicalTypeId::Enum;
    let left = add_cast_to_type(context, left, &input_type, try_cast)?;
    let right = add_cast_to_type(context, right, &input_type, try_cast)?;
    let left = crate::collation_binding::push_collation(context, left, &input_type)?;
    let right = crate::collation_binding::push_collation(context, right, &input_type)?;
    Ok(Expression::comparison(comparison_type, left, right).into())
}

/// DuckDB's `TryBindLambdaOrJson`: an arrow (`->`) that does not bind as a lambda may
/// be the JSON arrow operator; when both fail the error mentions both attempts.
fn try_bind_lambda_or_json<B: ExpressionBinder + ?Sized>(
    binder: &mut B,
    expr: &mut ParsedExpression,
    functions: &ScalarFunctionSet,
    depth: u64,
) -> Result<BindResult> {
    use roastedduck_ast::LambdaSyntaxType;
    let syntax = match &expr.kind {
        ParsedExpressionKind::Function(function) => function.children().find_map(|child| match &child.kind {
            ParsedExpressionKind::Lambda(lambda) => Some(lambda.syntax_type),
            _ => None,
        }),
        _ => None,
    };
    let keyword_syntax = syntax == Some(LambdaSyntaxType::LambdaKeyword);
    // The `lambda_syntax` setting may reject the deprecated single arrow.
    let context = binder.binder_ref().context.clone();
    let setting = match context.function_client.settings() {
        Some(settings) if !keyword_syntax => settings
            .current_setting("lambda_syntax")?
            .as_str()
            .map(str::to_uppercase)
            .unwrap_or_default(),
        _ => String::new(),
    };
    // DuckDB 2.0 rejects the single arrow unless `lambda_syntax = 'ENABLE_SINGLE_ARROW'`.
    let invalid_syntax = setting != "ENABLE_SINGLE_ARROW" && syntax == Some(LambdaSyntaxType::SingleArrow);
    // every arrow lambda warns, also those stored before v2.0.0 (`SINGLE_ARROW_STORAGE`)
    let warn_deprecated_syntax = setting == "DEFAULT"
        && matches!(
            syntax,
            Some(LambdaSyntaxType::SingleArrow | LambdaSyntaxType::SingleArrowStorage)
        );
    // `DUCKDB_LOG_WARNING(context, msg)`.
    let warn_deprecated = || -> Result<()> {
        if warn_deprecated_syntax {
            context.log_warning(DEPRECATED_LAMBDA_ARROW)?;
        }
        Ok(())
    };
    let result = match bind_lambda_function(binder, expr, functions, depth) {
        Err(error)
            if invalid_syntax && error.kind() == roastedduck_common::ErrorKind::ParameterNotResolved =>
        {
            return Err(Error::binder(DEPRECATED_LAMBDA_ARROW));
        }
        result => result?,
    };
    let BindResult::Unbound(lambda_error) = result else {
        if invalid_syntax {
            return Err(Error::binder(DEPRECATED_LAMBDA_ARROW));
        }
        warn_deprecated()?;
        return Ok(result);
    };
    if keyword_syntax {
        return Ok(BindResult::Unbound(lambda_error));
    }
    // Not a lambda: the arrow is the JSON operator, bound as an argument of the function.
    let location = expr.location();
    let json_result = bind_scalar_function(binder, expr, functions, depth, location)?;
    Ok(match json_result {
        BindResult::Unbound(json_error) => BindResult::error(format!(
            "failed to bind function, either: {}\n or: {}",
            lambda_error.error.raw_message(),
            json_error.error.raw_message()
        )),
        bound @ BindResult::Bound(_) => bound,
    })
}

/// The error for the single arrow unless `lambda_syntax = 'ENABLE_SINGLE_ARROW'`.
const DEPRECATED_LAMBDA_ARROW: &str = "Deprecated lambda arrow (->) detected. Please transition to the new lambda \
     syntax, i.e.., lambda x, i: x + i, before DuckDB's next release.\nUse SET \
     lambda_syntax='ENABLE_SINGLE_ARROW' to revert to the deprecated behavior.\nFor more information, see \
     https://duckdb.org/docs/current/sql/functions/lambda.html.";

/// DuckDB's `LambdaExpression::InvalidParametersErrorMessage`.
const INVALID_LAMBDA_PARAMETERS: &str =
    "Invalid lambda parameters! Parameters must be unqualified comma-separated names like x or (x, y).";

/// DuckDB's `ExpressionBinder::BindLambdaFunction`: binds the ordinary arguments,
/// then the lambda body with its parameters in scope; the body is attached to the bound
/// function and the columns it captures become extra arguments.
fn bind_lambda_function<B: ExpressionBinder + ?Sized>(
    binder: &mut B,
    expr: &mut ParsedExpression,
    functions: &ScalarFunctionSet,
    depth: u64,
) -> Result<BindResult> {
    // Derive the position from the overload. List functions take their
    // lambda after the list, while invoke takes the lambda first.
    let Some((lambda_index, bind_lambda)) = functions.functions.iter().find_map(|function| {
        let position = function.arguments.iter().position(|arg| arg.id() == LogicalTypeId::Lambda)?;
        Some((position, function.bind_lambda?))
    }) else {
        return Ok(BindResult::error("This scalar function does not support lambdas!"));
    };
    let location = expr.location();
    let call_text = expr.to_string();
    let ParsedExpressionKind::Function(function) = &mut expr.kind else {
        return Err(Error::internal("expected a function call"));
    };
    let is_operator = function.is_operator;
    let no_match = || {
        BindResult::error(format!(
            "No function matches the given name and argument types: '{call_text}'. You might need to add explicit type \
             casts."
        ))
    };
    if function
        .arguments
        .get(lambda_index)
        .map(|argument| argument.expression.expression_class())
        != Some(ExpressionClass::Lambda)
    {
        return Ok(no_match());
    }
    let mut child_types = Vec::with_capacity(function.arguments.len());
    let mut error = None;
    for (index, child) in function.children_mut().enumerate() {
        if index == lambda_index {
            child_types.push(LogicalType::simple(LogicalTypeId::Lambda));
            continue;
        }
        if child.expression_class() == ExpressionClass::Lambda {
            return Ok(no_match());
        }
        binder.bind_child(child, depth, &mut error)?;
        if let Some(error) = error {
            return Ok(BindResult::Unbound(error));
        }
        let bound = peek_bound(child).ok_or_else(|| Error::internal("lambda function argument not bound"))?;
        child_types.push(bound.return_type.clone());
    }
    if lambda_index == 1 && !matches!(
        child_types[0].id(),
        LogicalTypeId::List | LogicalTypeId::Array | LogicalTypeId::SqlNull | LogicalTypeId::Unknown
    ) {
        return Ok(BindResult::error(
            "Invalid LIST argument during lambda function binding!",
        ));
    }

    let is_reduce = matches!(
        function.function_name().as_bytes(),
        b"list_reduce" | b"array_reduce" | b"reduce"
    );
    // Bind the lambda body with a dummy binding for its parameters.
    let ParsedExpressionKind::Lambda(lambda) = &mut function.arguments[lambda_index].expression.kind else {
        return Err(Error::internal("expected a lambda"));
    };
    let parameters = lambda_parameters(lambda).ok_or_else(|| Error::binder(INVALID_LAMBDA_PARAMETERS))?;
    let mut names = Vec::with_capacity(parameters.len());
    let mut aliases = Vec::with_capacity(parameters.len());
    for parameter in parameters {
        let ParsedExpressionKind::ColumnRef(column) = &parameter.kind else {
            return Err(Error::binder(INVALID_LAMBDA_PARAMETERS));
        };
        if column.column_names.len() != 1 {
            return Err(Error::binder(INVALID_LAMBDA_PARAMETERS));
        }
        names.push(column.column_names[0].clone());
        aliases.push(parameter.to_string());
    }
    let mut table_alias = aliases.join(", ");
    if aliases.len() > 1 {
        table_alias = format!("({table_alias})");
    }
    let parameter_count = names.len() as u64;
    let bind_body =
        |binder: &mut B, body: &mut ParsedExpression, children: &[LogicalType]| -> Result<Expression> {
            let types = (0..names.len())
                .map(|index| bind_lambda(children, index))
                .collect::<Result<Vec<_>>>()?;
            binder
                .state()
                .lambda_bindings
                .push(Binding::dummy(types, names.clone(), &table_alias)?);
            // BindExpression leaves the root unpositioned. A JSON arrow
            // binding attempt may already have bound this expression.
            let bound = if is_bound(body) {
                take_bound(body).map(BindResult::Bound)
            } else {
                binder.bind_expression(body, depth, false)
            };
            binder.state().lambda_bindings.pop();
            match bound? {
                BindResult::Bound(body) => Ok(body),
                BindResult::Unbound(error) => Err(error.error),
            }
        };
    let original = is_reduce.then(|| lambda.expr.clone());
    let mut body = bind_body(binder, &mut lambda.expr, &child_types)?;
    if let Some(mut original) = original {
        // The body can widen the accumulator. Bind again with that type
        // so the references and operations agree on their physical layout.
        let context = binder.binder_ref().context.clone();
        let element = child_types[0].child_type().unwrap_or(&child_types[0]);
        let (seed, source) = match child_types.get(2) {
            Some(initial) => (initial, "initial value"),
            None => (element, "list element"),
        };
        let accumulator = context
            .try_max_logical_type(seed, &body.return_type)
            .ok_or_else(|| {
                Error::binder(format!(
                    "No common super type between {source} type {seed} and lambda return type {}",
                    body.return_type
                ))
            })?;
        if child_types.len() == 3 || accumulator != *element {
            child_types.truncate(2);
            child_types.push(accumulator.clone());
            body = bind_body(binder, &mut original, &child_types)?;
            // DECIMAL arithmetic can add precision on every bind.
            let decimal = |ty: &LogicalType| ty.contains_type(|t| t.id() == LogicalTypeId::Decimal);
            if body.return_type != accumulator && (decimal(&body.return_type) || decimal(&accumulator)) {
                body = add_cast_to_type(&context, body, &accumulator, false)?;
            }
        }
    }

    // Collect the arguments, preserving the lambda position until binding completes.
    let mut bound_lambda = BoundLambdaExpression {
        lambda_expr: body,
        captures: Vec::new(),
        parameter_count,
        parameter_names: names,
    };
    let outer_bindings = binder.state_ref().lambda_bindings.clone();
    let unnests = binder.unnest_bindings();
    let mut lambda_expr = std::mem::replace(
        &mut bound_lambda.lambda_expr,
        Expression::constant(roastedduck_types::Value::null(LogicalType::SQLNULL)),
    );
    capture_lambda_columns(
        &mut lambda_expr,
        &mut bound_lambda,
        &LambdaScope {
            outer: &outer_bindings,
            unnests: &unnests,
        },
        bind_lambda,
        &child_types,
    )?;
    bound_lambda.lambda_expr = lambda_expr;
    let lambda_input = LambdaInput {
        parameter_names: bound_lambda.parameter_names.clone(),
        parameter_count: parameter_count as usize,
        return_type: bound_lambda.lambda_expr.return_type.clone(),
    };
    let mut children = Vec::with_capacity(function.arguments.len());
    let mut lambda_node = Some(Expression::new(
        ExpressionType::Lambda,
        LogicalType::simple(LogicalTypeId::Lambda),
        ExpressionKind::Lambda(Box::new(bound_lambda)),
    ));
    for (index, child) in function.children_mut().enumerate() {
        if index == lambda_index {
            children.push(
                lambda_node
                    .take()
                    .ok_or_else(|| Error::internal("lambda bound twice"))?,
            );
        } else {
            children.push(take_bound(child)?);
        }
    }

    let context = binder.binder_ref().context.clone();
    let result = FunctionBinder::new(&context)
        .with_lambda(lambda_input)
        .bind_scalar_function(functions, children, is_operator)?;
    let mut bound = result.map_err(|error| error.with_location(location).error)?;
    let ExpressionKind::Function(bound_function) = &mut bound.kind else {
        return Ok(bound.into());
    };
    if bound_function.children.len() <= lambda_index {
        return Err(Error::internal("lambda function lost its lambda argument"));
    }
    let lambda_child = bound_function.children.remove(lambda_index);
    let ExpressionKind::Lambda(bound_lambda) = lambda_child.kind else {
        return Err(Error::internal("lambda argument was rewritten"));
    };
    let BoundLambdaExpression {
        lambda_expr,
        captures,
        ..
    } = *bound_lambda;
    let lambda_expr = match &bound_function.function.lambda_cast {
        Some(target) => add_cast_to_type(&context, lambda_expr, target, false)?,
        None => lambda_expr,
    };
    // The parameters of enclosing lambdas, innermost first, then the captured columns.
    let mut offset = 0;
    for binding in outer_bindings.iter().rev() {
        for column in (0..binding.names.len()).rev() {
            bound_function.children.push(Expression::reference(
                binding.names[column].clone(),
                binding.types[column].clone(),
                offset,
            ));
            offset += 1;
        }
    }
    bound_function.children.extend(captures);
    let keeps_lambda = bound_function
        .bind_info
        .as_ref()
        .and_then(|data| {
            data.as_any()
                .downcast_ref::<roastedduck_function::ListLambdaBindData>()
        })
        .is_none_or(|data| data.has_lambda);
    if keeps_lambda {
        if lambda_expr.is_volatile() {
            bound_function.function.stability = roastedduck_function::Stability::Volatile;
        } else if lambda_expr.requires_rebind() {
            bound_function.function.stability = roastedduck_function::Stability::ConsistentWithinQuery;
            binder.binder_ref().set_always_require_rebind();
        }
        bound_function.lambda = Some(Box::new(lambda_expr));
    }
    Ok(bound.into())
}

/// The input chunk position of a parameter of an enclosing lambda (DuckDB's
/// `GetLambdaParamIndex`).
fn outer_parameter_index(outer: &[Binding], parameter_count: u64, lambda_index: usize, column: u64) -> u64 {
    let later: usize = outer[lambda_index + 1..]
        .iter()
        .map(|binding| binding.names.len())
        .sum();
    later as u64 + (outer[lambda_index].names.len() as u64 - column - 1) + parameter_count
}

/// What a lambda body sees around it: the enclosing lambdas' parameters and the UNNEST
/// nodes it may not reference.
struct LambdaScope<'a> {
    outer: &'a [Binding],
    unnests: &'a [(u64, u64)],
}

/// DuckDB's `CaptureLambdaColumns`: lambda parameters and captured columns of the body
/// become references into the lambda's input chunk.
fn capture_lambda_columns(
    expr: &mut Expression,
    lambda: &mut BoundLambdaExpression,
    scope: &LambdaScope<'_>,
    bind_lambda: BindLambda,
    child_types: &[LogicalType],
) -> Result<()> {
    let outer = scope.outer;
    if let ExpressionKind::ColumnRef(column) = &expr.kind
        && scope
            .unnests
            .iter()
            .any(|&(table, count)| column.binding.table_index == table && column.binding.column_index < count)
    {
        return Err(Error::binder("UNNEST in lambda expressions is not supported"));
    }
    match &expr.kind {
        ExpressionKind::Subquery(_) => Err(Error::binder(
            "subqueries in lambda expressions are not supported",
        )),
        ExpressionKind::Constant(_) => Ok(()),
        ExpressionKind::LambdaRef(reference) => {
            let lambda_index = reference.lambda_index as usize;
            let column = reference.binding.column_index;
            let alias = expr.alias.clone();
            *expr = if !outer.is_empty() && lambda_index != outer.len() {
                let binding = outer
                    .get(lambda_index)
                    .ok_or_else(|| Error::internal("Failed to bind lambda parameter internally"))?;
                let ty = binding
                    .types
                    .get(column as usize)
                    .cloned()
                    .ok_or_else(|| Error::internal("Failed to bind lambda parameter internally"))?;
                let name = binding.names[column as usize].clone();
                Expression::reference(
                    name,
                    ty,
                    outer_parameter_index(outer, lambda.parameter_count, lambda_index, column),
                )
            } else {
                let ty = bind_lambda(child_types, column as usize)?;
                Expression::reference(alias, ty, lambda.parameter_count - column - 1)
            };
            Ok(())
        }
        ExpressionKind::ColumnRef(_) | ExpressionKind::Parameter(_) => {
            let outer_count: usize = outer.iter().map(|binding| binding.names.len()).sum();
            let offset = outer_count as u64 + lambda.parameter_count + lambda.captures.len() as u64;
            let replacement = Expression::reference(expr.alias.clone(), expr.return_type.clone(), offset);
            let original = std::mem::replace(expr, replacement);
            lambda.captures.push(original);
            Ok(())
        }
        _ => expr.try_for_each_child_mut(|child| {
            capture_lambda_columns(child, lambda, scope, bind_lambda, child_types)
        }),
    }
}
