//! Serialization of bound expressions (DuckDB's `Expression::Serialize` and the
//! hand-written `Serialize` of function, aggregate and window expressions), through the
//! property structs generated from `expression.json`.

use std::sync::PoisonError;

use roastedduck_common::{Error, Result};
use roastedduck_function::ListLambdaBindData;
use roastedduck_serde::{SerializeObject, Serializer};

use super::{
    BoundAggregateExpression, BoundCaseCheck, BoundFunctionExpression, BoundOrderByNode, BoundOrderModifier,
    BoundParameterData, BoundWindowExpression, Expression, ExpressionKind,
};

use crate::function_serialization::{
    serialize_aggregate_function, serialize_scalar_function, serialize_scalar_function_with,
};
use crate::generated::{expression as properties, nodes, result_modifier};
use crate::{ColumnBinding, ExpressionType};

impl SerializeObject for Expression {
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        // DuckDB 2.0 represents these operators as scalar functions. Rust
        // retains dedicated expression nodes in the execution engine.
        let function_form = serializer.should_serialize(roastedduck_serde::StorageVersion::V2_0_0)
            && matches!(
                self.kind,
                ExpressionKind::Cast(_) | ExpressionKind::Between(_) | ExpressionKind::Comparison(_)
            );
        properties::Expression {
            expression_class: if function_form {
                crate::ExpressionClass::BoundFunction
            } else {
                self.expression_class()
            },
            expression_type: self.expression_type,
            alias: &self.alias,
            query_location: self.query_location,
            query_location_length: self.query_location_length,
        }
        .serialize_fields(serializer)?;
        if function_form {
            return serialize_operator_function(self, serializer);
        }
        let return_type = &self.return_type;
        match &self.kind {
            ExpressionKind::Aggregate(aggregate) => serialize_aggregate(self, aggregate, serializer),
            ExpressionKind::Between(between) => properties::LegacyBoundBetweenExpression {
                input: &between.input,
                lower: &between.lower,
                upper: &between.upper,
                lower_inclusive: between.lower_inclusive,
                upper_inclusive: between.upper_inclusive,
            }
            .serialize_fields(serializer),
            ExpressionKind::Case(case) => properties::BoundCaseExpression {
                return_type,
                case_checks: &case.case_checks,
                else_expr: &case.else_expr,
            }
            .serialize_fields(serializer),
            ExpressionKind::Cast(cast) => properties::LegacyBoundCastExpression {
                child: &cast.child,
                return_type,
                try_cast: cast.try_cast,
            }
            .serialize_fields(serializer),
            ExpressionKind::ColumnRef(column) => properties::BoundColumnRefExpression {
                return_type,
                binding: &column.binding,
                depth: column.depth,
            }
            .serialize_fields(serializer),
            ExpressionKind::Comparison(comparison) => properties::LegacyBoundComparisonExpression {
                left: &comparison.left,
                right: &comparison.right,
            }
            .serialize_fields(serializer),
            ExpressionKind::Conjunction(conjunction) => properties::BoundConjunctionExpression {
                children: &conjunction.children,
            }
            .serialize_fields(serializer),
            ExpressionKind::Constant(constant) => properties::BoundConstantExpression {
                value: &constant.value,
            }
            .serialize_fields(serializer),
            ExpressionKind::Default => {
                properties::BoundDefaultExpression { return_type }.serialize_fields(serializer)
            }
            ExpressionKind::Function(function) => serialize_function(self, function, serializer),
            ExpressionKind::Lambda(lambda) => properties::BoundLambdaExpression {
                return_type,
                lambda_expr: &lambda.lambda_expr,
                captures: &lambda.captures,
                parameter_count: lambda.parameter_count,
                parameter_names: &lambda.parameter_names,
            }
            .serialize_fields(serializer),
            ExpressionKind::LambdaRef(lambda_ref) => properties::BoundLambdaRefExpression {
                return_type,
                binding: &lambda_ref.binding,
                lambda_index: lambda_ref.lambda_index,
                depth: lambda_ref.depth,
            }
            .serialize_fields(serializer),
            ExpressionKind::Operator(operator) => properties::BoundOperatorExpression {
                return_type,
                children: &operator.children,
            }
            .serialize_fields(serializer),
            ExpressionKind::Parameter(parameter) => {
                let data = parameter
                    .parameter_data
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                properties::BoundParameterExpression {
                    identifier: &parameter.identifier,
                    return_type,
                    parameter_data: &data,
                }
                .serialize_fields(serializer)
            }
            ExpressionKind::Reference(reference) => properties::BoundReferenceExpression {
                return_type,
                index: reference.index,
            }
            .serialize_fields(serializer),
            ExpressionKind::Unnest(unnest) => properties::BoundUnnestExpression {
                return_type,
                child: &unnest.child,
            }
            .serialize_fields(serializer),
            ExpressionKind::Window(window) => serialize_window(self, window, serializer),
            // Planning replaces these by operators; DuckDB has no serialization for them.
            ExpressionKind::Subquery(_) | ExpressionKind::Expanded(_) => Err(Error::serialization(format!(
                "Unsupported type for serialization of {}",
                self.expression_class().name()
            ))),
        }
    }
}

roastedduck_serde::impl_pointee_serialize!(Expression, BoundOrderModifier, BoundParameterData);

fn serialize_operator_function(expression: &Expression, serializer: &mut dyn Serializer) -> Result<()> {
    use roastedduck_types::LogicalType;
    let (name, children, arguments, is_operator) = match &expression.kind {
        ExpressionKind::Cast(cast) => (
            if cast.materialization {
                "__internal_compressed_materialization_cast"
            } else {
                "__cast"
            },
            vec![&cast.child],
            vec![cast.child.return_type.clone()],
            true,
        ),
        ExpressionKind::Comparison(comparison) => (
            roastedduck_ast::expression_type_to_operator(expression.expression_type),
            vec![&comparison.left, &comparison.right],
            vec![LogicalType::ANY; 2],
            true,
        ),
        ExpressionKind::Between(between) => (
            "__between",
            vec![&between.input, &between.lower, &between.upper],
            vec![LogicalType::ANY; 3],
            false,
        ),
        _ => unreachable!(),
    };
    serializer.write_property(200, "return_type", &expression.return_type)?;
    serializer.write_property(201, "children", &children)?;
    let data = |s: &mut dyn Serializer| match &expression.kind {
        ExpressionKind::Cast(cast) => {
            s.write_property(100, "try_cast", &cast.try_cast)?;
            s.write_property(101, "is_default_cast", &cast.default_cast)
        }
        ExpressionKind::Between(between) => {
            s.write_property(100, "lower_inclusive", &between.lower_inclusive)?;
            s.write_property(101, "upper_inclusive", &between.upper_inclusive)
        }
        _ => Ok(()),
    };
    let materialization = matches!(&expression.kind, ExpressionKind::Cast(cast) if cast.materialization);
    crate::function_serialization::FunctionProperties {
        name: name.into(),
        arguments: &arguments,
        named_arguments: &[],
        original_arguments: &[],
        catalog_name: if materialization { b"system" } else { &[] },
        schema_name: if materialization { b"main" } else { &[] },
    }
    .serialize(serializer, Some(&data))?;
    serializer.write_property(202, "is_operator", &is_operator)
}

/// `BoundFunctionExpression::Serialize`.
fn serialize_function(
    expression: &Expression,
    function: &BoundFunctionExpression,
    serializer: &mut dyn Serializer,
) -> Result<()> {
    serializer.write_property(200, "return_type", &expression.return_type)?;
    // The executor keeps invoke's body separately from its vector inputs.
    // DuckDB retains a lambda in argument zero and serializes that same
    // bound lambda, including its arity, in the function data.
    if let Some(invoke) = function.bind_info.as_deref()
        .and_then(|data| data.as_any().downcast_ref::<roastedduck_function::InvokeBindData>())
    {
        let body = function.lambda.as_deref()
            .ok_or_else(|| Error::serialization("Cannot serialize invoke without its lambda"))?;
        let lambda = Expression::new(
            roastedduck_ast::ExpressionType::Lambda,
            roastedduck_types::LogicalType::simple(roastedduck_types::LogicalTypeId::Lambda),
            ExpressionKind::Lambda(Box::new(super::BoundLambdaExpression {
                lambda_expr: body.clone(),
                captures: Vec::new(),
                parameter_count: invoke.parameter_count as u64,
                parameter_names: invoke.parameter_names.clone(),
            })),
        );
        let children: Vec<_> = std::iter::once(&lambda).chain(&function.children).collect();
        serializer.write_property(201, "children", &children)?;
        let write = |serializer: &mut dyn Serializer| {
            serializer.write_property_with_default(101, "lambda_expr", &Some(&lambda))
        };
        serialize_scalar_function_with(serializer, &function.function, &write)?;
        return serializer.write_property(202, "is_operator", &function.is_operator);
    }
    serializer.write_property(201, "children", &function.children)?;
    let lambda_data = function
        .bind_info
        .as_ref()
        .and_then(|data| data.as_any().downcast_ref::<ListLambdaBindData>());
    match lambda_data {
        Some(data) => {
            // `ListLambdaBindData::Serialize`, with the lambda the expression keeps.
            let write = |serializer: &mut dyn Serializer| {
                serializer.write_property(100, "return_type", &data.return_type)?;
                serializer.write_property_with_default(101, "lambda_expr", &function.lambda.as_ref())?;
                serializer.write_property(102, "has_index", &data.has_index)?;
                serializer.write_property_with_default(103, "has_initial", &data.has_initial)
            };
            serialize_scalar_function_with(serializer, &function.function, &write)?;
        }
        None => serialize_scalar_function(serializer, function)?,
    }
    serializer.write_property(202, "is_operator", &function.is_operator)
}

/// `BoundAggregateExpression::Serialize`.
fn serialize_aggregate(
    expression: &Expression,
    aggregate: &BoundAggregateExpression,
    serializer: &mut dyn Serializer,
) -> Result<()> {
    serializer.write_property(200, "return_type", &expression.return_type)?;
    serializer.write_property(201, "children", &aggregate.children)?;
    serialize_aggregate_function(serializer, &aggregate.function, aggregate.bind_info.as_deref())?;
    serializer.write_property(203, "aggregate_type", &aggregate.aggr_type)?;
    serializer.write_property_with_default(204, "filter", &aggregate.filter.as_ref())?;
    serializer.write_property_with_default(205, "order_bys", &aggregate.order_bys.as_ref())?;
    let export = aggregate.function.ops.is_state_export();
    serializer.write_optional_with(206, "state_export", !export, |s| {
        let (name, value) = if export { ("STATE_EXPORT", 2) } else { ("NONE", 1) };
        roastedduck_serde::write_enum(s, name, |s| s.write_u8(value));
        Ok(())
    })
}

/// `BoundWindowExpression::Serialize`.
fn serialize_window(
    expression: &Expression,
    window: &BoundWindowExpression,
    serializer: &mut dyn Serializer,
) -> Result<()> {
    serializer.write_property(200, "return_type", &expression.return_type)?;
    serializer.write_property(201, "children", &window.children)?;
    if expression.expression_type == ExpressionType::WindowAggregate {
        let aggregate = window
            .aggregate
            .as_ref()
            .ok_or_else(|| Error::internal("window aggregate without its aggregate"))?;
        serialize_aggregate_function(serializer, aggregate, window.bind_info.as_deref())?;
    }
    serializer.write_property(202, "partitions", &window.partitions)?;
    serializer.write_property(203, "orders", &window.orders)?;
    serializer.write_property_with_default(204, "filters", &window.filter_expr.as_ref())?;
    serializer.write_property(205, "ignore_nulls", &window.ignore_nulls)?;
    serializer.write_property(206, "start", &window.start)?;
    serializer.write_property(207, "end", &window.end)?;
    serializer.write_property_with_default(208, "start_expr", &window.start_expr.as_ref())?;
    serializer.write_property_with_default(209, "end_expr", &window.end_expr.as_ref())?;
    serializer.write_property_with_default(210, "offset_expr", &window.offset_expr.as_ref())?;
    serializer.write_property_with_default(211, "default_expr", &window.default_expr.as_ref())?;
    serializer.write_property(212, "exclude_clause", &window.exclude_clause)?;
    serializer.write_property(213, "distinct", &window.distinct)?;
    serializer.write_property(214, "arg_orders", &window.arg_orders)?;
    if let Some(info) = &window.sql_range {
        info.write(serializer)?;
    } else if serializer.options().serialize_default_values {
        super::WindowRangeInfo::default().write(serializer)?;
    }
    Ok(())
}

impl roastedduck_serde::Serialize for BoundCaseCheck {
    fn serialize(&self, serializer: &mut dyn Serializer) -> Result<()> {
        serializer.write_object(&nodes::BoundCaseCheck {
            when_expr: &self.when_expr,
            then_expr: &self.then_expr,
        })
    }
}

impl roastedduck_serde::Serialize for BoundOrderByNode {
    fn serialize(&self, serializer: &mut dyn Serializer) -> Result<()> {
        serializer.write_object(&nodes::BoundOrderByNode {
            order_type: self.order_type,
            null_order: self.null_order,
            expression: &self.expression,
        })
    }
}

impl SerializeObject for BoundOrderModifier {
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        result_modifier::BoundOrderModifier { orders: &self.orders }.serialize_fields(serializer)
    }
}

impl SerializeObject for BoundParameterData {
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        nodes::BoundParameterData {
            value: &self.value,
            return_type: &self.return_type,
        }
        .serialize_fields(serializer)
    }
}

impl roastedduck_serde::Serialize for ColumnBinding {
    fn serialize(&self, serializer: &mut dyn Serializer) -> Result<()> {
        serializer.write_object(&nodes::ColumnBinding {
            table_index: self.table_index,
            column_index: self.column_index,
        })
    }
}
