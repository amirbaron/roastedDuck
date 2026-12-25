//! What follows an expression (DuckDB 2.0.1's `Indirection` rules of
//! `transform_expression.cpp`): `.field`, `.method(...)`, `[i]`, `[a:b:c]` and `!`, and
//! the arguments of function and method calls (`transform_select.cpp`'s
//! `NamedFunctionArgument` and `PositionalFunctionArgument`).

use super::expression::{MethodArguments, expression_is_unqualified_star};
use super::prelude::*;
use crate::build;

/// `OperatorExpression::EmptySliceBound`: a missing slice bound, `list_value()` (stored
/// as the 1.5 constant `INTEGER[] []` before v2.0.0).
fn empty_slice_bound() -> ParsedExpression {
    ParsedExpression::empty_slice_bound()
}

/// An empty slice bound returned by a rule of its own, which takes the rule's location.
fn located_empty_slice_bound(parse_result: &ParseResult) -> ParsedExpression {
    let mut bound = empty_slice_bound();
    if let Some(offset) = parse_result.offset() {
        bound.query_location = Some(offset as u64);
        bound.query_location_length = parse_result.length().map_or(0, |length| length as u32);
    }
    bound
}

impl PegTransformer {
    /// `TransformIsNull`: `ISNULL`.
    pub(super) fn transform_is_null_rule(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        self.transform_child(parse_result.list()?, 0)
    }

    /// `TransformNamedFunctionArgument`: `name := value`, the value named by its alias.
    pub(super) fn transform_named_function_argument(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let name: String = self.transform_child(list, 0)?;
        let expression: ParsedExpression = self.transform_child(list, 2)?;
        Ok(expression.with_alias(name))
    }

    /// `TransformPositionalFunctionArgument`.
    pub(super) fn transform_positional_function_argument(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        self.transform_child(parse_result.list()?, 0)
    }

    /// `TransformDotMethodOperator`: `.method(arguments)`.
    pub(super) fn transform_dot_method_operator(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        self.transform_child(parse_result.list()?, 1)
    }

    /// `TransformDotColumnOperator`: `.field`, a constant for `struct_extract`.
    pub(super) fn transform_dot_column_operator(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        let field: String = self.transform_child(parse_result.list()?, 1)?;
        Ok(build::varchar_constant(&field))
    }

    /// `TransformMethodExpression`: `method(arguments)`, a function whose first argument
    /// (the expression it is called on) is added by `BaseExpression`.
    pub(super) fn transform_method_expression(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let method: String = self.transform_child(list, 0)?;
        let MethodArguments {
            distinct,
            mut arguments,
            order_bys,
            has_ignore_nulls,
            ..
        } = self.transform_function_arguments(list.child(1)?)?;
        if arguments.len() == 1 && expression_is_unqualified_star(&arguments[0]) {
            // COUNT(*) becomes COUNT()
            arguments.clear();
        }
        if has_ignore_nulls {
            return Err(Error::parser(
                "RESPECT/IGNORE NULLS is not supported for non-window functions",
            ));
        }
        let mut result = build::function(&method, arguments);
        if let ParsedExpressionKind::Function(function) = &mut result.kind {
            function.distinct = distinct;
            if !order_bys.is_empty() {
                function.order_bys = OrderModifier { orders: order_bys };
            }
        }
        Ok(result)
    }

    /// `TransformSliceExpression`: `[i]` (`ARRAY_EXTRACT`) or `[a:b:c]` (`ARRAY_SLICE`),
    /// without the sliced expression.
    pub(super) fn transform_slice_expression(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        let bounds = self.transform_slice_bound(parse_result.list()?.child(1)?)?;
        match bounds.len() {
            0 => Err(Error::parser("Empty subscript '[]' is not allowed")),
            1 => Ok(ParsedExpression::operator(ExpressionType::ArrayExtract, bounds)),
            _ => Ok(ParsedExpression::operator(ExpressionType::ArraySlice, bounds)),
        }
    }

    /// `TransformSliceBound`: `Expression? SliceUpperBound?`.
    fn transform_slice_bound(&mut self, parse_result: &ParseResult) -> Result<Vec<ParsedExpression>> {
        let list = parse_result.list()?;
        let start: Option<ParsedExpression> = self.transform_optional(list, 0)?;
        let Some(upper) = list.optional(1)? else {
            return Ok(start.into_iter().collect());
        };
        let mut bounds = vec![start.unwrap_or_else(empty_slice_bound)];
        // SliceUpperBound <- MinusStepSliceBound / EndStepSliceBound
        let alternative = upper.list()?.choice(0)?;
        let upper_list = alternative.list()?;
        if alternative.name == "MinusStepSliceBound" {
            // ':' '-' StepSliceBound
            bounds.push(empty_slice_bound());
            bounds.push(self.transform_step_slice_bound(upper_list.child(2)?)?);
        } else {
            // EndSliceBound StepSliceBound?
            bounds.push(self.transform_end_slice_bound(upper_list.child(0)?)?);
            if let Some(step) = upper_list.optional(1)? {
                bounds.push(self.transform_step_slice_bound(step)?);
            }
        }
        Ok(bounds)
    }

    /// `TransformEndSliceBound`: `':' Expression?`.
    fn transform_end_slice_bound(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        match parse_result.list()?.optional(1)? {
            Some(expression) => self.transform(expression),
            // the rule's result gets the rule's location (`SetResultLocation`)
            None => Ok(located_empty_slice_bound(parse_result)),
        }
    }

    /// `TransformStepSliceBound`: `':' Expression?`.
    fn transform_step_slice_bound(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        match parse_result.list()?.optional(1)? {
            Some(expression) => self.transform(expression),
            // the rule's result gets the rule's location (`SetResultLocation`)
            None => Ok(located_empty_slice_bound(parse_result)),
        }
    }
}
