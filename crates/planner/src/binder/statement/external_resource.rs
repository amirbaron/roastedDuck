//! `CREATE / REGISTER / DESTROY EXTERNAL RESOURCE` and the external resource clause of
//! `ATTACH TO` (DuckDB 2.0.1's `bind_external_resource.cpp` and `Binder::BindExternalResource`
//! of `bind_attach.cpp`).

use roastedduck_ast::{
    ExternalResourceOperation, ExternalResourceOptions, ExternalResourceStatement, ParsedExpression,
};
use roastedduck_common::platform_order::{UnorderedOrder, string_hash};
use roastedduck_common::{ByteString, CaseInsensitiveMap, Error, ErrorKind, Result};
use roastedduck_types::Value;

use crate::binder::{BindScope, BoundStatement};
use crate::expression_binder::{ExpressionBinder, TableFunctionBinder, parameter_not_resolved};
use crate::operator::{BoundExternalResource, LogicalKind, LogicalOperator};
use crate::prepared::StatementReturnType;

/// `Binder::BindExternalResourceValue`: an option or handle evaluated to a constant, names read
/// as strings as table function arguments are.
fn bind_external_resource_value(scope: &mut BindScope<'_>, expression: &ParsedExpression) -> Result<Value> {
    let mut expression = expression.clone();
    let bound = {
        let (inner, outer) = scope.split();
        let mut binder =
            TableFunctionBinder::new(inner, outer, "External resource", "External resource parameter");
        binder.bind(&mut expression, true)?
    };
    if bound.has_parameter() {
        return Err(parameter_not_resolved());
    }
    scope.context.evaluator.evaluate_scalar(&bound)
}

/// `Binder::BindExternalResourceParams`: every option evaluated, in the iteration order of
/// DuckDB's `unordered_map<string, Value>` filled in the order of the parsed options.
fn bind_external_resource_params(
    scope: &mut BindScope<'_>,
    parsed_params: &CaseInsensitiveMap<ParsedExpression, ByteString>,
) -> Result<Vec<(ByteString, Value)>> {
    let mut values: Vec<(ByteString, Value)> = Vec::new();
    for (name, expression) in parsed_params.iter() {
        values.push((name.clone(), bind_external_resource_value(scope, expression)?));
    }
    // The parsed options never repeat a name (the transformer refuses duplicates), so every
    // insertion adds a key.
    let mut order = UnorderedOrder::default();
    for (position, (name, _)) in values.iter().enumerate() {
        order.insert(string_hash(name.as_bytes()), position, |a: &usize, b: &usize| {
            values[*a].0 == values[*b].0
        });
    }
    let mut slots: Vec<Option<(ByteString, Value)>> = values.into_iter().map(Some).collect();
    Ok(order
        .order()
        .into_iter()
        .filter_map(|slot| slots[order.keys()[slot]].take())
        .collect())
}

/// `Settings::Get<EnableExternalAccessSetting>`: every external resource verb runs callbacks
/// that reach outside the database.
fn check_external_access(scope: &BindScope<'_>) -> Result<()> {
    let enabled = scope
        .binder
        .context
        .function_client
        .settings()
        .and_then(|settings| settings.current_setting("enable_external_access").ok())
        .and_then(|value| value.as_bool())
        .unwrap_or(true);
    if enabled {
        return Ok(());
    }
    Err(Error::new(
        ErrorKind::Permission,
        "External resources are disabled through configuration",
    ))
}

/// `Binder::Bind(ExternalResourceStatement &)`.
pub(super) fn bind_external_resource(
    scope: &mut BindScope<'_>,
    statement: &ExternalResourceStatement,
) -> Result<BoundStatement> {
    // Every verb runs the resource type's callbacks (create/status, resolve, destroy), which
    // reach outside the database: refused up front.
    check_external_access(scope)?;
    let mut data = BoundExternalResource {
        operation: statement.operation,
        type_name: String::new(),
        name: statement.name.clone(),
        params: roastedduck_common::OrderedMap::default(),
        handle: Value::null(roastedduck_types::LogicalType::SQLNULL),
    };
    // A durable resource is registered under its name, so every verb needs one.
    if data.name.is_empty() {
        return Err(Error::binder("EXTERNAL RESOURCE requires a name (AS <name>)"));
    }
    if statement.operation != ExternalResourceOperation::Destroy {
        // CREATE / REGISTER: the resource type is a string literal; only the create params
        // need resolving.
        data.type_name.clone_from(&statement.type_name);
        data.params = bind_external_resource_params(scope, &statement.options)?
            .into_iter()
            .collect();
        if statement.operation == ExternalResourceOperation::Register {
            let handle = statement
                .handle
                .as_deref()
                .ok_or_else(|| Error::internal("REGISTER EXTERNAL RESOURCE without a handle"))?;
            data.handle = bind_external_resource_value(scope, handle)?;
            if data.handle.is_null() {
                return Err(Error::binder(
                    "REGISTER EXTERNAL RESOURCE: the handle must not be NULL",
                ));
            }
        }
    }
    scope.with_properties(|properties| properties.return_type = StatementReturnType::Nothing);
    Ok(super::success(LogicalOperator::new(
        LogicalKind::ExternalResource(Box::new(data)),
    )))
}

/// `Binder::BindExternalResource`: the external resource clause of `ATTACH TO`. The reference
/// form names a registered resource, looked up when the statement runs; the create form's
/// params are evaluated here.
pub(super) fn bind_attach_external_resource(
    scope: &mut BindScope<'_>,
    external_resource: &mut ExternalResourceOptions,
) -> Result<()> {
    // Provisioning or borrowing a resource runs the resource type's callbacks and attaches to
    // the endpoint they hand back, both of which reach outside the database.
    check_external_access(scope)?;
    if !external_resource.reference_name.is_empty() {
        return Ok(());
    }
    let parsed = std::mem::take(&mut external_resource.parsed_params);
    external_resource.params = bind_external_resource_params(scope, &parsed)?
        .into_iter()
        .map(|(name, value)| (String::from_utf8_lossy(name.as_bytes()).into_owned(), value))
        .collect();
    Ok(())
}
