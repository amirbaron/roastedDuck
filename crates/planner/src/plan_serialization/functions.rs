//! Rebind catalog functions and restore typed aggregate and window state.

use super::{
    Error, ExpressionType, FunctionHeader, Input, LogicalType, PlanReader, Result, optional, pointer,
};
use crate::expression::BoundOrderModifier;
use crate::{Expression, ExpressionKind};

impl PlanReader<'_> {
    pub(super) fn catalog_function(
        &self,
        d: Input<'_>,
        call: FunctionHeader,
        mut children: Vec<Expression>,
        target: LogicalType,
    ) -> Result<Expression> {
        let context = self.context.ok_or_else(|| {
            Error::not_implemented(roastedduck_common::byte_format!(
                "A catalog is required for {}",
                call.name.name()
            ))
        })?;
        let entry = call.entry(context, roastedduck_catalog::CatalogType::ScalarFunction)?;
        let roastedduck_catalog::EntryKind::ScalarFunction(functions) = &entry.entry.kind else {
            return Err(Error::serialization("Expected a scalar function"));
        };
        let binder = crate::function_binder::FunctionBinder::new(context);
        let index =
            binder.bind_function(functions.name.as_bytes(), &functions.functions, &call.arguments)??;
        if call.has_data && call.name.name() == "invoke" {
            let body = d.read_object_property(504, "function_data", |d| self.child(d, 101, "lambda_expr"))?;
            let is_operator = d.read_property(202, "is_operator")?;
            let ExpressionKind::Lambda(lambda) = body.kind else {
                return Err(Error::serialization("Expected a lambda in invoke bind data"));
            };
            let Some(ExpressionKind::Lambda(argument)) = children.first().map(|child| &child.kind) else {
                return Err(Error::serialization("Missing invoke lambda argument"));
            };
            if argument.parameter_count != lambda.parameter_count
                || argument.parameter_names != lambda.parameter_names
                || lambda.parameter_count >= children.len() as u64
                || lambda.lambda_expr.return_type != target
            {
                return Err(Error::serialization("Inconsistent invoke lambda"));
            }
            children.remove(0);
            let mut function = functions.functions[index].clone();
            function.return_type = target;
            function.arguments = call.arguments;
            let data = roastedduck_function::InvokeBindData {
                parameter_count: lambda.parameter_count as usize,
                parameter_names: lambda.parameter_names,
            };
            let mut expr =
                Expression::function(function, children, Some(std::sync::Arc::new(data)), is_operator);
            if let ExpressionKind::Function(bound) = &mut expr.kind {
                bound.lambda = Some(Box::new(lambda.lambda_expr));
            }
            return Ok(expr);
        }
        if call.has_data && functions.functions[index].bind_lambda.is_some() {
            let (data, body) = d.read_object_property(504, "function_data", |d| {
                let return_type = d.read_property(100, "return_type")?;
                let body = optional(d, 101, "lambda_expr", |d| pointer(d, |d| self.expression(d)))?;
                let data = roastedduck_function::ListLambdaBindData {
                    return_type,
                    has_lambda: body.is_some(),
                    has_index: d.read_property(102, "has_index")?,
                    has_initial: d.read_property_with_default(103, "has_initial")?,
                };
                Ok((data, body))
            })?;
            let is_operator = d.read_property(202, "is_operator")?;
            let mut function = functions.functions[index].clone();
            function.return_type = target;
            function.arguments = call.arguments;
            let mut expr =
                Expression::function(function, children, Some(std::sync::Arc::new(data)), is_operator);
            if let ExpressionKind::Function(bound) = &mut expr.kind {
                bound.lambda = body.map(Box::new);
            }
            return Ok(expr);
        }
        if call.has_data
            && let Some(deserialize) = functions.functions[index].deserialize
        {
            let mut function = functions.functions[index].clone();
            function.return_type = target;
            function.arguments = call.arguments;
            let data =
                d.read_object_property(504, "function_data", |d| deserialize(d, &mut function, context))?;
            let is_operator = d.read_property(202, "is_operator")?;
            if function.arguments.len() != children.len()
                || function
                    .arguments
                    .iter()
                    .zip(&children)
                    .any(|(arg, child)| arg.physical_type() != child.return_type.physical_type())
            {
                return Err(Error::serialization(
                    "Serialized function input types do not match",
                ));
            }
            let mut expr = Expression::function(function, children, data, is_operator);
            if matches!(call.name.name().as_bytes(), b"date_part" | b"datepart")
                && let Some(fields) = expr.return_type.struct_children()
                && let ExpressionKind::Function(bound) = &mut expr.kind
            {
                let names = fields
                    .iter()
                    .map(|(name, _)| roastedduck_types::Value::try_varchar(name))
                    .collect::<Result<Vec<_>>>()?;
                bound.dropped_arguments.push((
                    0,
                    Expression::constant(roastedduck_types::Value::list(LogicalType::VARCHAR, names)),
                ));
            }
            return Ok(expr);
        }
        if call.has_data
            && (call.name.name().starts_with(b"__internal_compress_")
                || call.name.name().starts_with(b"__internal_decompress_"))
        {
            // CMStringDecompressSerialize only stores the input arguments.
            // The enclosing expression carries the original VARCHAR alias.
            let string = call.name.name() == "__internal_decompress_string";
            let (arguments, return_type) = d.read_object_property(504, "function_data", |d| {
                let arguments = d.read_property::<Vec<LogicalType>>(100, "arguments")?;
                let result = if string {
                    target.clone()
                } else {
                    d.read_property(101, "return_type")?
                };
                Ok((arguments, result))
            })?;
            let is_operator = d.read_property(202, "is_operator")?;
            if return_type != target || arguments != call.arguments {
                return Err(Error::serialization(
                    "Inconsistent compressed materialization types",
                ));
            }
            let mut function = functions
                .functions
                .iter()
                .find(|f| {
                    f.arguments == arguments
                        && (f.return_type == target
                            || (string
                                && target.id() == roastedduck_types::LogicalTypeId::Varchar
                                && f.return_type == LogicalType::VARCHAR)
                            || (call.name.name() == "__internal_decompress_geometry_point"
                                && target.id() == roastedduck_types::LogicalTypeId::Geometry))
                })
                .cloned()
                .ok_or_else(|| Error::serialization("Unknown compressed materialization overload"))?;
            function.return_type = target;
            function.clear_catalog_entry();
            return Ok(Expression::function(function, children, None, is_operator));
        }
        if call.has_data {
            // Variable-return constructors store the logical type as their
            // only bind data. Rebinding must reproduce that type.
            match call.name.name().as_bytes() {
                b"list_aggr" | b"list_aggregate" | b"array_aggr" | b"array_aggregate" => {
                    // list_aggregate removes the aggregate's trailing constants
                    // from its own runtime arguments. Restore them from the
                    // nested call before binding it over the list elements.
                    let aggregate = d.read_object_property(504, "function_data", |d| {
                        optional(d, 100, "bind_data", |d| {
                            pointer(d, |d| {
                                let result_type: LogicalType = d.read_property(1, "stype")?;
                                let aggregate = self.child(d, 2, "aggr_expr")?;
                                if aggregate.return_type != result_type || result_type != target {
                                    return Err(Error::serialization(
                                        "Inconsistent list aggregate result type",
                                    ));
                                }
                                Ok(aggregate)
                            })
                        })
                    })?;
                    if let Some(aggregate) = aggregate {
                        let ExpressionKind::Aggregate(aggregate) = aggregate.kind else {
                            return Err(Error::serialization("Expected a nested aggregate"));
                        };
                        children.extend(
                            aggregate
                                .children
                                .into_iter()
                                .skip(1)
                                .filter(Expression::is_foldable),
                        );
                    }
                }
                b"nextval" | b"currval" => {
                    let definition: Option<roastedduck_ast::CreateInfo> =
                        d.read_object_property(504, "function_data", |d| {
                            d.read_property_with_default(100, "sequence_create_info")
                        })?;
                    if let Some(definition) = definition {
                        let roastedduck_ast::CreateInfoKind::Sequence(seq) = definition.kind else {
                            return Err(Error::serialization("Expected sequence metadata"));
                        };
                        // Resolve the serialized catalog identity before binding the
                        // call. The live catalog owns the sequence counter.
                        context.get_entry(
                            &definition.catalog,
                            &definition.schema,
                            roastedduck_catalog::CatalogType::Sequence,
                            &seq.name,
                            false,
                        )?;
                    }
                }
                b"equi_width_bins" => d.read_object_property(504, "function_data", |_| Ok(()))?,
                b"struct_pack" | b"struct_insert" | b"struct_update" | b"row" | b"union_value"
                | b"list_value" | b"array_value" => {
                    let declared: LogicalType = d.read_object_property(504, "function_data", |d| {
                        d.read_property(100, "variable_return_type")
                    })?;
                    if declared != target {
                        return Err(Error::serialization(
                            "Inconsistent serialized function return type",
                        ));
                    }
                }
                _ => {
                    return Err(Error::not_implemented(roastedduck_common::byte_format!(
                        "Binary scalar bind data for {}",
                        call.name.name()
                    )));
                }
            }
        }
        let is_operator = d.read_property(202, "is_operator")?;
        let start = children
            .len()
            .checked_sub(call.names.len())
            .ok_or_else(|| Error::serialization("Missing named function arguments"))?;
        for (child, name) in children[start..].iter_mut().zip(&call.names) {
            child.alias.clone_from(name);
        }
        let mut result =
            binder.bind_scalar_overload(functions.functions[index].clone(), children, is_operator)?;
        if let ExpressionKind::Function(function) = &mut result.kind {
            function.named_arguments = call.names;
        }
        // Rebinding can widen the result again, e.g. round(DECIMAL(4,0), -1)
        // has already widened its input to fit the possible carry.
        if result.return_type != target {
            return crate::function_binder::add_cast_to_type(context, result, &target, false);
        }
        Ok(result)
    }

    pub(super) fn window(&self, d: Input<'_>, ty: ExpressionType) -> Result<Expression> {
        let (target, children, aggregate, bind_info, dropped_arguments) =
            if ty == ExpressionType::WindowAggregate {
                let expr = self.aggregate(d, true)?;
                let ExpressionKind::Aggregate(agg) = expr.kind else {
                    return Err(Error::serialization("Expected an aggregate in window function"));
                };
                (
                    expr.return_type,
                    agg.children,
                    Some(agg.function),
                    agg.bind_info,
                    agg.dropped_arguments,
                )
            } else {
                (
                    d.read_property(200, "return_type")?,
                    self.expressions(d, 201, "children")?,
                    None,
                    None,
                    Vec::new(),
                )
            };
        let window = crate::expression::BoundWindowExpression {
            aggregate,
            bind_info,
            children,
            dropped_arguments,
            partition_stats: Vec::new(),
            partitions: self.expressions(d, 202, "partitions")?,
            orders: self.orders(d, 203)?,
            filter_expr: optional(d, 204, "filters", |d| pointer(d, |d| self.expression(d)))?,
            ignore_nulls: d.read_property(205, "ignore_nulls")?,
            start: d.read_property(206, "start")?,
            end: d.read_property(207, "end")?,
            start_expr: optional(d, 208, "start_expr", |d| pointer(d, |d| self.expression(d)))?,
            end_expr: optional(d, 209, "end_expr", |d| pointer(d, |d| self.expression(d)))?,
            offset_expr: optional(d, 210, "offset_expr", |d| pointer(d, |d| self.expression(d)))?,
            default_expr: optional(d, 211, "default_expr", |d| pointer(d, |d| self.expression(d)))?,
            exclude_clause: d.read_property(212, "exclude_clause")?,
            distinct: d.read_property(213, "distinct")?,
            arg_orders: self.orders(d, 214)?,
            sql_range: crate::expression::WindowRangeInfo::read(d)?,
        };
        Ok(Expression::new(
            ty,
            target,
            ExpressionKind::Window(Box::new(window)),
        ))
    }

    pub(super) fn aggregate(&self, d: Input<'_>, window: bool) -> Result<Expression> {
        let target: LogicalType = d.read_property(200, "return_type")?;
        let children = self.expressions(d, 201, "children")?;
        let call = FunctionHeader::read(d)?;
        let context = self.context.ok_or_else(|| {
            Error::not_implemented(roastedduck_common::byte_format!(
                "A catalog is required for {}",
                call.name.name()
            ))
        })?;
        if !call.names.is_empty() {
            return Err(Error::not_implemented(
                "Named aggregate arguments in binary plans",
            ));
        }
        let entry = call.entry(context, roastedduck_catalog::CatalogType::AggregateFunction)?;
        let roastedduck_catalog::EntryKind::AggregateFunction(functions) = &entry.entry.kind else {
            return Err(Error::serialization("Expected an aggregate function"));
        };
        let binder = crate::function_binder::FunctionBinder::new(context);
        let mut function = binder.bind_aggregate_overload(functions, &call.arguments)??;
        if call.name.path.len() == 1 {
            function.clear_catalog_entry();
        }
        let restored = if call.has_data {
            if let Some(deserialize) = function.deserialize {
                function.arguments = call.arguments;
                // Exported aggregates still bind the original implementation
                // and wrap it only after the state layout has been restored.
                let value_type = if target.is_aggregate_state() {
                    if matches!(
                        call.name.name().as_bytes(),
                        b"approx_quantile" | b"reservoir_quantile"
                    ) {
                        let arg = function
                            .arguments
                            .first()
                            .ok_or_else(|| Error::serialization("Missing quantile input"))?
                            .clone();
                        if function.return_type.id() == roastedduck_types::LogicalTypeId::List {
                            LogicalType::list(arg)
                        } else {
                            arg
                        }
                    } else {
                        function.return_type.clone()
                    }
                } else {
                    target.clone()
                };
                function.return_type = value_type.clone();
                Some(d.read_object_property(504, "function_data", |d| {
                    deserialize(d, &mut function, &value_type)
                })?)
            } else {
                return Err(Error::not_implemented(roastedduck_common::byte_format!(
                    "Binary aggregate bind data for {}",
                    call.name.name()
                )));
            }
        } else {
            None
        };
        let (aggr_type, filter, order_bys) = if window {
            // These are properties of the window itself (202 onward).
            (crate::expression::AggregateType::NonDistinct, None, None)
        } else {
            let aggr_type = d.read_property(203, "aggregate_type")?;
            let filter = optional(d, 204, "filter", |d| pointer(d, |d| self.expression(d)))?;
            let order_bys = optional(d, 205, "order_bys", |d| {
                pointer(d, |d| {
                    Ok(BoundOrderModifier {
                        orders: self.orders(d, 100)?,
                    })
                })
            })?;
            (aggr_type, filter, order_bys)
        };
        let mut result = if let Some(bind_info) = restored {
            Expression::new(
                ExpressionType::BoundAggregate,
                function.return_type.clone(),
                ExpressionKind::Aggregate(Box::new(crate::expression::BoundAggregateExpression {
                    function,
                    children,
                    bind_info,
                    aggr_type,
                    filter,
                    order_bys,
                    dropped_arguments: Vec::new(),
                })),
            )
        } else {
            binder.bind_aggregate_function(function, children, filter, aggr_type, order_bys)?
        };
        let mode = if window {
            1
        } else {
            d.read_property_with_explicit_default(206, "state_export", 1_u8)?
        };
        match mode {
            1 if result.return_type != target => {
                return crate::function_binder::add_cast_to_type(context, result, &target, false);
            }
            1 => {}
            2 if target.is_aggregate_state() => {
                let ExpressionKind::Aggregate(aggregate) = &mut result.kind else {
                    return Err(Error::serialization("Missing exported aggregate"));
                };
                // The state layout is fixed at initial bind. Optimization may
                // remove constant order keys, so deriving it again is unsafe.
                aggregate.function = roastedduck_function::aggregate::export::set_state_export(
                    &aggregate.function,
                    &target.without_alias(),
                    target.clone(),
                );
                result.return_type = target;
            }
            _ => return Err(Error::serialization("Invalid aggregate state export mode")),
        }
        Ok(result)
    }
}
