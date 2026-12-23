//! `json_serialize_plan` (DuckDB's `json_serialize_plan.cpp`): the logical plans of SQL
//! statements as JSON, optionally optimized.

use std::any::Any;
use std::sync::Arc;

use roastedduck_common::stack::grow_to;
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::{
    BindInput, FunctionClient, FunctionData, FunctionState, ScalarFunction, ScalarFunctionSet,
};
use roastedduck_optimizer::{Optimizer, OptimizerConfig};
use roastedduck_planner::{ClientContext, ColumnBindingResolver, LogicalOperator, PlanDepth, Planner};
use roastedduck_serde::SerializationOptions;
use roastedduck_serde::json::{JsonOptions, JsonSerializer, JsonValue, write_json};
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, Value, Vector};

use crate::json_executors::{ColumnBuilder, StrBuilder, StrInput, addressable, all_constant};
use crate::json_type;

/// The options of a `json_serialize_plan` call (`JsonSerializePlanBindData`), and the
/// connection that plans the statements.
#[derive(Debug)]
struct SerializePlanBindData {
    json: JsonOptions,
    format: bool,
    optimize: bool,
    client: Arc<FunctionClient>,
}

impl FunctionData for SerializePlanBindData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// `JsonSerializePlanBind`.
fn serialize_plan_bind(
    _: &mut ScalarFunction,
    input: &BindInput<'_>,
) -> Result<Option<Arc<dyn FunctionData>>> {
    let Some(first) = input.argument_types.first() else {
        return Err(Error::binder("json_serialize_plan takes at least one argument"));
    };
    if first.id() != LogicalTypeId::Varchar && first.id() != LogicalTypeId::StringLiteral {
        return Err(Error::new(
            ErrorKind::InvalidType,
            "json_serialize_plan first argument must be a VARCHAR",
        ));
    }
    let mut json = JsonOptions::default();
    let mut format = false;
    let mut optimize = false;
    for i in 1..input.argument_types.len() {
        let alias = input
            .aliases
            .get(i)
            .map_or(b"".as_slice(), roastedduck_common::ByteString::as_bytes);
        let value = input.required_constant("json_serialize_plan", i, &String::from_utf8_lossy(alias))?;
        let flag = |name: &[u8]| -> Result<bool> {
            if input.argument_types[i].id() != LogicalTypeId::Boolean {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "json_serialize_plan: '{name}' argument must be a boolean"
                )));
            }
            Ok(value.as_bool().unwrap_or(false))
        };
        match alias {
            b"skip_null" => json.skip_null = flag(alias)?,
            b"skip_empty" => json.skip_empty = flag(alias)?,
            b"skip_default" => json.skip_default = flag(alias)?,
            b"format" => format = flag(alias)?,
            b"optimize" => optimize = flag(alias)?,
            _ => {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "json_serialize_plan: Unknown argument \"{alias}\""
                )));
            }
        }
    }
    Ok(Some(Arc::new(SerializePlanBindData {
        json,
        format,
        optimize,
        client: Arc::clone(input.client),
    })))
}

/// The plan of each statement of `sql` (the body of `JsonSerializePlanFunction`).
fn serialize_plans(sql: &str, data: &SerializePlanBindData) -> Result<Vec<JsonValue>> {
    let statements = roastedduck_parser::parse(sql)?;
    let context = data
        .client
        .transaction_context()
        .and_then(|context| context.downcast::<ClientContext>().ok())
        .ok_or_else(|| Error::invalid_input("json_serialize_plan: No client context available"))?;
    let mut plans = Vec::with_capacity(statements.len());
    for statement in statements {
        let planned = Planner::new(Arc::clone(&context)).create_plan(statement)?;
        let mut plan = planned
            .plan
            .ok_or_else(|| Error::invalid_input("json_serialize_plan: statement cannot be planned, parameters need to have a known value to serialize the plan"))?;
        if data.optimize {
            // `Optimizer::Optimize`, which runs whether or not `enable_optimizer` is set.
            let mut config = data
                .client
                .settings()
                .map_or_else(OptimizerConfig::default, |settings| {
                    OptimizerConfig::from_settings(settings.as_ref())
                });
            config.enabled = true;
            let mut optimizer = Optimizer::new(Arc::clone(&context), config);
            optimizer.reserve_table_indexes(planned.table_index_count);
            let stack = PlanDepth::of(&mut plan).stack_size();
            plan = grow_to(stack, || optimizer.optimize(plan))?;
        }
        let stack = PlanDepth::of(&mut plan).stack_size();
        plans.push(grow_to(stack, || serialize_plan(plan, data.json))?);
    }
    Ok(plans)
}

fn serialize_plan(mut plan: LogicalOperator, options: JsonOptions) -> Result<JsonValue> {
    ColumnBindingResolver::resolve(&mut plan)?;
    plan.resolve_operator_types()?;
    if let Some(operator) = plan.unserializable_operator() {
        return Err(Error::invalid_input(format!(
            "Operator '{}' does not support serialization",
            operator.name()
        )));
    }
    JsonSerializer::serialize(&plan, options, SerializationOptions::default())
}

/// `{"error":false,"plans":[...]}`, or the error as `{"error":true,...}`.
fn serialize_plan_document(sql: &str, data: &SerializePlanBindData) -> String {
    let document = match serialize_plans(sql, data) {
        Ok(plans) => JsonValue::Object(vec![
            ("error".into(), JsonValue::Bool(false)),
            ("plans".into(), JsonValue::Array(plans)),
        ]),
        Err(error) => {
            let mut entries = vec![
                ("error".into(), JsonValue::Bool(true)),
                (
                    "error_type".into(),
                    JsonValue::Str(error.kind().display_name().to_ascii_lowercase()),
                ),
                (
                    "error_message".into(),
                    JsonValue::ByteStr(error.raw_message_bytes().into()),
                ),
            ];
            entries.extend(
                error
                    .extra_info()
                    .into_iter()
                    .map(|(key, value)| (key.into(), JsonValue::ByteStr(value.into()))),
            );
            JsonValue::Object(entries)
        }
    };
    write_json(&document, data.format)
}

/// `JsonSerializePlanFunction`.
fn serialize_plan_rows(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let data = state
        .bind_data
        .as_deref()
        .and_then(|data| data.as_any().downcast_ref::<SerializePlanBindData>())
        .ok_or_else(|| Error::invalid_input("json_serialize_plan: No client context available"))?;
    let constant = all_constant(args);
    let rows = if constant { 1 } else { args.len() };
    let column = addressable(args.column(0), rows);
    let input = StrInput::new(&column);
    let mut builder = StrBuilder::default();
    for row in 0..rows {
        match input.get(row) {
            Some(sql) => {
                let sql = String::from_utf8_lossy(sql);
                builder.push(serialize_plan_document(&sql, data).as_bytes());
            }
            None => builder.push_null(),
        }
    }
    *result = builder.finish(&json_type())?;
    if constant {
        result.make_constant();
    }
    Ok(())
}

/// `JSONFunctions::GetSerializePlanFunction`: the SQL and five BOOLEAN options.
pub(crate) fn serialize_plan_function() -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new("json_serialize_plan");
    let mut arguments = vec![LogicalType::VARCHAR];
    arguments.resize(1 + 5, LogicalType::BOOLEAN);
    let mut function =
        ScalarFunction::new("json_serialize_plan", arguments, json_type(), serialize_plan_rows)
            .with_bind(serialize_plan_bind);
    function.trailing_defaults = vec![Value::boolean(false); 5];
    set.add(function);
    set
}
