//! SQL RANGE origins. Execution compares ORDER BY with computed endpoints.
//! Export must recover the offset from the live arithmetic after rewrites,
//! without keeping a second executable copy of an offset or a subquery.

use roastedduck_ast::{OrderType, ParsedExpression, ParsedExpressionKind, QualifiedName, WindowBoundary};
use roastedduck_common::Result;
use roastedduck_function::cast::ValueCast;
use roastedduck_serde::{DeserializeObject, Deserializer, SerializeObject, Serializer};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

use super::{BoundFunctionExpression, BoundWindowExpression, Expression, ExpressionKind};

pub(crate) fn is_offset(boundary: WindowBoundary) -> bool {
    matches!(
        boundary,
        WindowBoundary::ExprPrecedingRange | WindowBoundary::ExprFollowingRange
    )
}

/// Casts added by the binder, outermost first. Casts the user wrote
/// inside the ORDER BY operand must remain in the exported SQL.
#[derive(Clone, Debug, PartialEq)]
struct RangeCast {
    source: LogicalType,
    target: LogicalType,
    try_cast: bool,
    default_cast: bool,
}

impl RangeCast {
    fn peel(expr: &Expression) -> Option<(Self, &Expression)> {
        let ExpressionKind::Cast(cast) = &expr.kind else {
            return None;
        };
        Some((
            Self {
                source: cast.child.return_type.clone(),
                target: expr.return_type.clone(),
                try_cast: cast.try_cast,
                default_cast: cast.default_cast,
            },
            &cast.child,
        ))
    }

    fn capture(mut expr: &Expression, original: &LogicalType) -> Option<Vec<Self>> {
        let mut casts = Vec::new();
        while !expr.return_type.equals_including_collation(original) {
            let (cast, child) = Self::peel(expr)?;
            casts.push(cast);
            expr = child;
        }
        Some(casts)
    }

    fn operand<'a>(mut expr: &'a Expression, casts: &[Self]) -> Option<&'a Expression> {
        for expected in casts {
            let (cast, child) = Self::peel(expr)?;
            if cast.try_cast != expected.try_cast
                || cast.default_cast != expected.default_cast
                || !cast.source.equals_including_collation(&expected.source)
                || !cast.target.equals_including_collation(&expected.target)
            {
                return None;
            }
            expr = child;
        }
        Some(expr)
    }
}

/// The operator and argument types from `BindRangeExpression`.
#[derive(Clone, Debug)]
struct RangeBoundary {
    name: QualifiedName,
    arguments: Vec<LogicalType>,
    return_type: LogicalType,
    order_type: LogicalType,
    offset_type: LogicalType,
    order_casts: Vec<RangeCast>,
    result_casts: Vec<RangeCast>,
    boundary: WindowBoundary,
    direction: OrderType,
}

fn signature(call: &BoundFunctionExpression) -> QualifiedName {
    let function = &call.function;
    let schema = if function.schema_name.is_empty() {
        Vec::new()
    } else {
        vec![function.schema_name.as_ref().into()]
    };
    QualifiedName::from_catalog_schema(function.catalog_name.as_ref(), schema, function.name.clone())
}

fn arithmetic(expr: &Expression) -> Option<(&BoundFunctionExpression, &Expression, &Expression)> {
    let ExpressionKind::Function(call) = &expr.kind else {
        return None;
    };
    let [order, offset] = call.children.as_slice() else {
        return None;
    };
    if !matches!(call.function.name.as_bytes(), b"+" | b"-") || !call.dropped_arguments.is_empty() {
        return None;
    }
    Some((call, order, offset))
}

impl RangeBoundary {
    fn capture(
        expr: &Expression,
        original_order: &LogicalType,
        original_offset: &LogicalType,
        boundary: WindowBoundary,
        direction: OrderType,
    ) -> Option<Self> {
        if !is_offset(boundary) {
            return None;
        }
        let (call, order, offset) = arithmetic(expr)?;
        Some(Self {
            name: signature(call),
            // DECIMAL arithmetic declares an incomplete signature. DuckDB
            // records the inputs before widening them to the kernel scale.
            arguments: if expr.return_type.id() == LogicalTypeId::Decimal {
                vec![original_order.clone(), original_offset.clone()]
            } else {
                call.function.arguments.clone()
            },
            return_type: expr.return_type.clone(),
            order_type: order.return_type.clone(),
            offset_type: offset.return_type.clone(),
            order_casts: RangeCast::capture(order, original_order)?,
            result_casts: Vec::new(),
            boundary,
            direction,
        })
    }

    fn matches_arguments(&self, call: &BoundFunctionExpression) -> bool {
        if self.arguments == call.function.arguments {
            return true;
        }
        // Validate the physical arguments against the decimal coercion rule.
        // A serialized function carries the kernel types, while the boundary
        // carries the logical inputs used to choose the overload.
        let Some((_, scale)) = self.return_type.decimal_properties() else {
            return false;
        };
        self.arguments.len() == 2
            && call.function.arguments.len() == 2
            && self
                .arguments
                .iter()
                .zip(&call.function.arguments)
                .all(|(logical, actual)| {
                    let Some((_, input_scale)) = logical.numeric_decimal_properties() else {
                        return false;
                    };
                    let expected = if input_scale == scale
                        && logical.physical_type() == self.return_type.physical_type()
                    {
                        logical
                    } else {
                        &self.return_type
                    };
                    expected.equals_including_collation(actual)
                })
    }

    fn offset<'a>(&self, endpoint: &'a Expression, order: &Expression) -> Option<&'a Expression> {
        let expr = RangeCast::operand(endpoint, &self.result_casts)?;
        let (call, input, offset) = arithmetic(expr)?;
        if self.name != signature(call)
            || !self.matches_arguments(call)
            || self.return_type != call.function.return_type
            || !self.return_type.equals_including_collation(&expr.return_type)
            || !self.order_type.equals_including_collation(&input.return_type)
            || !self.offset_type.equals_including_collation(&offset.return_type)
            || !RangeCast::operand(input, &self.order_casts)?.equals(order)
        {
            return None;
        }
        Some(offset)
    }
}

#[derive(Clone, Debug, Default)]
pub struct WindowRangeInfo {
    literals: [Option<ParsedExpression>; 2],
    order_type: LogicalType,
    boundaries: [Option<RangeBoundary>; 2],
    order_casts: Vec<RangeCast>,
}

fn numeric_literal(expr: &ParsedExpression) -> Option<Value> {
    let value = match &expr.kind {
        ParsedExpressionKind::Constant(c) => c.value().ok()?.clone(),
        ParsedExpressionKind::Cast(c) if !c.try_cast => {
            let ty = c.target_type().try_default_bind().ok()?;
            if !ty.is_numeric() {
                return None;
            }
            numeric_literal(&c.child)?.default_cast_as(&ty).ok()?
        }
        _ => return None,
    };
    (value.logical_type().is_numeric() && !value.is_null()).then_some(value)
}

impl WindowRangeInfo {
    pub(crate) fn retain(
        order: &Expression,
        endpoints: [(WindowBoundary, Option<&Expression>); 2],
    ) -> Option<Box<Self>> {
        if !endpoints.iter().any(|(kind, _)| is_offset(*kind)) {
            return None;
        }
        let literals = endpoints.map(|(kind, expr)| {
            if !is_offset(kind) {
                return None;
            }
            Some(ParsedExpression::constant(expr?.as_constant()?.clone()))
        });
        Some(Box::new(Self {
            literals,
            order_type: order.return_type.clone(),
            boundaries: [None, None],
            order_casts: Vec::new(),
        }))
    }

    pub(crate) fn capture_arithmetic(
        &mut self,
        index: usize,
        kind: WindowBoundary,
        direction: OrderType,
        expr: &Expression,
        offset_type: &LogicalType,
    ) {
        self.boundaries[index] = RangeBoundary::capture(expr, &self.order_type, offset_type, kind, direction);
    }

    pub(crate) fn capture_casts(&mut self, order: &Expression, endpoints: [Option<&Expression>; 2]) {
        let Some(casts) = RangeCast::capture(order, &self.order_type) else {
            self.boundaries = [None, None];
            return;
        };
        self.order_casts = casts;
        for (origin, expr) in self.boundaries.iter_mut().zip(endpoints) {
            if let (Some(boundary), Some(expr)) = (origin.as_mut(), expr) {
                if let Some(casts) = RangeCast::capture(expr, &boundary.return_type) {
                    boundary.result_casts = casts;
                } else {
                    *origin = None;
                }
            }
        }
    }

    pub(crate) fn order<'a>(&self, window: &'a BoundWindowExpression) -> Option<&'a Expression> {
        let [order] = window.orders.as_slice() else {
            return None;
        };
        let input = RangeCast::operand(&order.expression, &self.order_casts)?;
        input
            .return_type
            .equals_including_collation(&self.order_type)
            .then_some(input)
    }

    pub(crate) fn offset<'a>(
        &self,
        window: &'a BoundWindowExpression,
        index: usize,
        endpoint: &'a Expression,
    ) -> Option<std::borrow::Cow<'a, Expression>> {
        use std::borrow::Cow;
        let order = self.order(window)?;
        let origin = self.boundaries[index].as_ref()?;
        let key = &window.orders[0];
        if origin.direction != key.order_type || origin.boundary != [window.start, window.end][index] {
            return None;
        }
        let literal = self.literals[index].as_ref().and_then(numeric_literal);
        if let Some(value) = &literal
            && endpoint.equals(&key.expression)
            && value.default_cast_as(&LogicalType::DOUBLE).ok()?.as_f64() == Some(0.0)
        {
            return Some(Cow::Owned(Expression::constant(value.clone())));
        }
        let offset = origin.offset(endpoint, order)?;
        if let Some(current) = offset.as_constant() {
            if current.is_null() {
                return None;
            }
            if let Some(value) = literal
                && current.logical_type().is_numeric()
                && value.default_cast_as(current.logical_type()).ok().as_ref() == Some(current)
            {
                return Some(Cow::Owned(Expression::constant(value)));
            }
        }
        Some(Cow::Borrowed(offset))
    }

    pub(super) fn write(&self, s: &mut dyn Serializer) -> Result<()> {
        s.write_property_with_default(215, "sql_range_start", &self.literals[0])?;
        s.write_property_with_default(216, "sql_range_end", &self.literals[1])?;
        s.write_property_with_explicit_default(
            217,
            "sql_range_order_type",
            &self.order_type,
            &LogicalType::INVALID,
        )?;
        s.write_property_with_default(218, "sql_range_start_boundary", &self.boundaries[0])?;
        s.write_property_with_default(219, "sql_range_end_boundary", &self.boundaries[1])?;
        s.write_property_with_default(220, "sql_range_order_casts", &self.order_casts)
    }

    pub(crate) fn read(d: &mut dyn Deserializer) -> Result<Option<Box<Self>>> {
        let literals = [
            d.read_property_with_default(215, "sql_range_start")?,
            d.read_property_with_default(216, "sql_range_end")?,
        ];
        let order_type =
            d.read_property_with_explicit_default(217, "sql_range_order_type", LogicalType::INVALID)?;
        let boundaries = [
            d.read_property_with_default(218, "sql_range_start_boundary")?,
            d.read_property_with_default(219, "sql_range_end_boundary")?,
        ];
        let order_casts = d.read_property_with_default(220, "sql_range_order_casts")?;
        if order_type == LogicalType::INVALID {
            return Ok(None);
        }
        Ok(Some(Box::new(Self {
            literals,
            order_type,
            boundaries,
            order_casts,
        })))
    }
}

impl SerializeObject for RangeCast {
    fn serialize_fields(&self, s: &mut dyn Serializer) -> Result<()> {
        s.write_property(100, "source_type", &self.source)?;
        s.write_property(101, "target_type", &self.target)?;
        s.write_property(102, "try_cast", &self.try_cast)?;
        s.write_property(103, "default_cast", &self.default_cast)
    }
}
impl DeserializeObject for RangeCast {
    fn deserialize_fields(d: &mut dyn Deserializer) -> Result<Self> {
        Ok(Self {
            source: d.read_property(100, "source_type")?,
            target: d.read_property(101, "target_type")?,
            try_cast: d.read_property(102, "try_cast")?,
            default_cast: d.read_property(103, "default_cast")?,
        })
    }
}
roastedduck_serde::impl_object_serde!(RangeCast);

impl SerializeObject for RangeBoundary {
    fn serialize_fields(&self, s: &mut dyn Serializer) -> Result<()> {
        s.write_property(100, "function_name", &self.name)?;
        s.write_property(101, "arguments", &self.arguments)?;
        s.write_property(102, "return_type", &self.return_type)?;
        s.write_property(103, "order_type", &self.order_type)?;
        s.write_property(104, "offset_type", &self.offset_type)?;
        s.write_property(105, "order_casts", &self.order_casts)?;
        s.write_property(106, "result_casts", &self.result_casts)?;
        s.write_property(107, "boundary", &self.boundary)?;
        s.write_property(108, "direction", &self.direction)
    }
}
impl DeserializeObject for RangeBoundary {
    fn deserialize_fields(d: &mut dyn Deserializer) -> Result<Self> {
        Ok(Self {
            name: d.read_property(100, "function_name")?,
            arguments: d.read_property(101, "arguments")?,
            return_type: d.read_property(102, "return_type")?,
            order_type: d.read_property(103, "order_type")?,
            offset_type: d.read_property(104, "offset_type")?,
            order_casts: d.read_property(105, "order_casts")?,
            result_casts: d.read_property(106, "result_casts")?,
            boundary: d.read_property(107, "boundary")?,
            direction: d.read_property(108, "direction")?,
        })
    }
}
roastedduck_serde::impl_pointee_serde!(RangeBoundary);
