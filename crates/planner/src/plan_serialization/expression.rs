//! Decode expression trees, preserving source locations and shared parameters.

use super::{
    ByteString, CastFunctionSet, Error, ExpressionType, FunctionHeader, Input, LogicalType, OptionalIdx,
    PlanReader, Result, items, object, pointer,
};
use crate::expression::{
    BoundBetweenExpression, BoundCaseCheck, BoundCaseExpression, BoundCastExpression,
    BoundColumnRefExpression, BoundOrderByNode, BoundReferenceExpression, BoundUnnestExpression,
};
use crate::{ColumnBinding, Expression, ExpressionClass, ExpressionKind};

pub(super) fn binding(d: Input<'_>) -> Result<ColumnBinding> {
    Ok(ColumnBinding::new(
        d.read_property_with_default(100, "table_index")?,
        d.read_property_with_default(101, "column_index")?,
    ))
}

impl PlanReader<'_> {
    pub(super) fn expressions(&self, d: Input<'_>, id: u16, name: &'static str) -> Result<Vec<Expression>> {
        items(d, id, name, |d| pointer(d, |d| self.expression(d)))
    }

    pub(super) fn child(&self, d: Input<'_>, id: u16, name: &'static str) -> Result<Expression> {
        d.on_property_begin(id, name)?;
        let child = pointer(d, |d| self.expression(d))?;
        d.on_property_end()?;
        Ok(child)
    }

    pub(super) fn orders(&self, d: Input<'_>, id: u16) -> Result<Vec<BoundOrderByNode>> {
        items(d, id, "orders", |d| {
            object(d, |d| {
                Ok(BoundOrderByNode::new(
                    d.read_property(100, "type")?,
                    d.read_property(101, "null_order")?,
                    self.child(d, 102, "expression")?,
                ))
            })
        })
    }

    pub(super) fn expression(&self, d: Input<'_>) -> Result<Expression> {
        use ExpressionClass as C;
        let class = d.read_property(100, "expression_class")?;
        let ty = d.read_property(101, "type")?;
        let alias = d.read_property_with_default(102, "alias")?;
        let location = d
            .read_property_with_explicit_default(103, "query_location", OptionalIdx(None))?
            .0;
        let length = d.read_property_with_default(104, "query_location_length")?;
        let mut expr = match class {
            C::BoundConstant => Expression::constant(d.read_property(200, "value")?),
            C::BoundDefault => {
                Expression::new(ty, d.read_property(200, "return_type")?, ExpressionKind::Default)
            }
            C::BoundColumnRef => Expression::new(
                ty,
                d.read_property(200, "return_type")?,
                ExpressionKind::ColumnRef(BoundColumnRefExpression {
                    binding: d.read_object_property(201, "binding", binding)?,
                    depth: d.read_property_with_default(202, "depth")?,
                }),
            ),
            C::BoundRef => Expression::new(
                ty,
                d.read_property(200, "return_type")?,
                ExpressionKind::Reference(BoundReferenceExpression {
                    index: d.read_property_with_default(201, "index")?,
                }),
            ),
            C::BoundCase => Expression::new(
                ty,
                d.read_property(200, "return_type")?,
                ExpressionKind::Case(Box::new(BoundCaseExpression {
                    case_checks: items(d, 201, "case_checks", |d| {
                        object(d, |d| {
                            Ok(BoundCaseCheck {
                                when_expr: self.child(d, 100, "when_expr")?,
                                then_expr: self.child(d, 101, "then_expr")?,
                            })
                        })
                    })?,
                    else_expr: self.child(d, 202, "else_expr")?,
                })),
            ),
            C::BoundConjunction => Expression::conjunction(ty, self.expressions(d, 200, "children")?),
            C::BoundOperator => Expression::operator(
                ty,
                d.read_property(200, "return_type")?,
                self.expressions(d, 201, "children")?,
            ),
            C::BoundUnnest => Expression::new(
                ty,
                d.read_property(200, "return_type")?,
                ExpressionKind::Unnest(Box::new(BoundUnnestExpression {
                    child: self.child(d, 201, "child")?,
                })),
            ),
            C::BoundCast => {
                let child = self.child(d, 200, "child")?;
                self.cast(
                    ty,
                    child,
                    d.read_property(201, "return_type")?,
                    d.read_property_with_default(202, "try_cast")?,
                    false,
                )?
            }
            C::BoundComparison => {
                Expression::comparison(ty, self.child(d, 200, "left")?, self.child(d, 201, "right")?)
            }
            C::BoundBetween => Expression::new(
                ty,
                LogicalType::BOOLEAN,
                ExpressionKind::Between(Box::new(BoundBetweenExpression {
                    input: self.child(d, 200, "input")?,
                    lower: self.child(d, 201, "lower")?,
                    upper: self.child(d, 202, "upper")?,
                    lower_inclusive: d.read_property_with_default(203, "lower_inclusive")?,
                    upper_inclusive: d.read_property_with_default(204, "upper_inclusive")?,
                })),
            ),
            C::BoundLambda => Expression::new(
                ty,
                d.read_property(200, "return_type")?,
                ExpressionKind::Lambda(Box::new(crate::expression::BoundLambdaExpression {
                    lambda_expr: self.child(d, 201, "lambda_expr")?,
                    captures: self.expressions(d, 202, "captures")?,
                    parameter_count: d.read_property_with_default(203, "parameter_count")?,
                    parameter_names: d.read_property_with_default(204, "parameter_names")?,
                })),
            ),
            C::BoundAggregate => self.aggregate(d, false)?,
            C::BoundWindow => self.window(d, ty)?,
            C::BoundFunction => self.function(d, ty)?,
            C::BoundParameter => {
                let identifier: ByteString = d.read_property_with_default(200, "identifier")?;
                let return_type = d.read_property(201, "return_type")?;
                d.on_property_begin(202, "parameter_data")?;
                let data = pointer(d, |d| {
                    Ok(crate::expression::BoundParameterData {
                        value: d.read_property(100, "value")?,
                        return_type: d.read_property(101, "return_type")?,
                    })
                })?;
                d.on_property_end()?;
                let mut parameters = self.parameters.borrow_mut();
                let parameter_data = if let Some(existing) = parameters.get(&identifier) {
                    existing.clone()
                } else {
                    let data = std::sync::Arc::new(std::sync::Mutex::new(data));
                    parameters.insert(identifier.clone(), data.clone());
                    data
                };
                Expression::new(
                    ty,
                    return_type,
                    ExpressionKind::Parameter(crate::expression::BoundParameterExpression {
                        identifier,
                        parameter_data,
                    }),
                )
            }
            _ => {
                return Err(Error::not_implemented(format!(
                    "Binary plan reader for {class:?}"
                )));
            }
        };
        expr.alias = alias;
        expr.query_location = location;
        expr.query_location_length = length;
        Ok(expr)
    }

    fn cast(
        &self,
        ty: ExpressionType,
        child: Expression,
        target: LogicalType,
        try_cast: bool,
        default: bool,
    ) -> Result<Expression> {
        let bound_cast = if default {
            CastFunctionSet::new().get_cast_function(&child.return_type, &target)?
        } else {
            self.casts.get_cast_function(&child.return_type, &target)?
        };
        Ok(Expression::new(
            ty,
            target,
            ExpressionKind::Cast(Box::new(BoundCastExpression {
                materialization: false,
                default_cast: default,
                child,
                try_cast,
                bound_cast,
            })),
        ))
    }

    fn function(&self, d: Input<'_>, ty: ExpressionType) -> Result<Expression> {
        let target = d.read_property(200, "return_type")?;
        let children = self.expressions(d, 201, "children")?;
        let call = FunctionHeader::read(d)?;
        let materialization = call.name.name() == "__internal_compressed_materialization_cast"
            && call.name.catalog() == "system"
            && call.name.schema_key() == roastedduck_ast::SchemaKey::main();
        if !call.has_data || !call.names.is_empty() || (call.name.path.len() != 1 && !materialization) {
            return self.catalog_function(d, call, children, target);
        }
        let op = call.name.name().as_bytes();
        if !materialization
            && !matches!(op, b"__cast" | b"__between")
            && op != roastedduck_ast::expression_type_to_operator(ty).as_bytes()
        {
            return self.catalog_function(d, call, children, target);
        }
        let name = call.name;
        let expr = match name.name().as_bytes() {
            b"__cast" | b"__internal_compressed_materialization_cast" => {
                let [child] = children
                    .try_into()
                    .map_err(|_| Error::serialization("Expected one cast argument"))?;
                let (try_cast, default) = d.read_object_property(504, "function_data", |d| {
                    Ok((
                        d.read_property(100, "try_cast")?,
                        d.read_property_with_default(101, "is_default_cast")?,
                    ))
                })?;
                let mut cast = self.cast(ty, child, target, try_cast, default)?;
                if materialization && let ExpressionKind::Cast(data) = &mut cast.kind {
                    if !default
                        || try_cast
                        || !data.child.return_type.is_integral()
                        || !cast.return_type.is_integral()
                    {
                        return Err(Error::serialization("Invalid compressed materialization cast"));
                    }
                    data.materialization = true;
                }
                cast
            }
            b"__between" => {
                let [input, lower, upper] = children
                    .try_into()
                    .map_err(|_| Error::serialization("Expected three BETWEEN arguments"))?;
                let (lower_inclusive, upper_inclusive) =
                    d.read_object_property(504, "function_data", |d| {
                        Ok((
                            d.read_property(100, "lower_inclusive")?,
                            d.read_property(101, "upper_inclusive")?,
                        ))
                    })?;
                Expression::new(
                    ty,
                    target,
                    ExpressionKind::Between(Box::new(BoundBetweenExpression {
                        input,
                        lower,
                        upper,
                        lower_inclusive,
                        upper_inclusive,
                    })),
                )
            }
            op if !op.is_empty() && op == roastedduck_ast::expression_type_to_operator(ty).as_bytes() => {
                let [left, right] = children
                    .try_into()
                    .map_err(|_| Error::serialization("Expected two comparison arguments"))?;
                d.read_object_property(504, "function_data", |_| Ok(()))?;
                Expression::comparison(ty, left, right)
            }
            _ => {
                return Err(Error::not_implemented(roastedduck_common::byte_format!(
                    "Binary scalar function reader for {}",
                    name.name()
                )));
            }
        };
        let _: bool = d.read_property(202, "is_operator")?;
        Ok(expr)
    }
}
