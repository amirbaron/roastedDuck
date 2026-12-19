//! DuckDB 2.0 window signatures. The parser preserves argument names until
//! binding, where optional arguments can leave a gap before the default.

use roastedduck_ast::{ExpressionType as E, WindowExcludeMode, WindowExpression};
use roastedduck_common::{ByteString, Error, Result, byte_format};
use roastedduck_types::{LogicalType, Value};

use super::expression_return_type;
use crate::context::ClientContext;
use crate::expression::Expression;
use crate::function_binder::{FunctionBinder, add_cast_to_type};

struct Signature {
    parameters: &'static [&'static [u8]],
    required: usize,
    bigint: Option<usize>,
    display: &'static str,
}

impl Signature {
    fn for_window(kind: E) -> Result<Self> {
        let (parameters, bigint, display): (&[&[u8]], _, _) = match kind {
            E::WindowRank | E::WindowRankDense | E::WindowRowNumber => (&[], None, "() -> BIGINT"),
            E::WindowPercentRank | E::WindowCumeDist => (&[], None, "() -> DOUBLE"),
            E::WindowNtile => (&[b"num_buckets"], Some(0), "(num_buckets BIGINT) -> BIGINT"),
            E::WindowFirstValue | E::WindowLastValue | E::WindowFill => {
                (&[b"expr"], None, "(expr ANY) -> ANY")
            }
            E::WindowNthValue => (&[b"expr", b"n"], Some(1), "(expr ANY, n BIGINT) -> ANY"),
            E::WindowLead | E::WindowLag => (
                &[b"col", b"offset", b"default"],
                Some(1),
                r#"(col T, "offset" BIGINT := 1, "default" ANY := NULL) -> T"#,
            ),
            _ => return Err(Error::internal("missing window function signature")),
        };
        let required = if matches!(kind, E::WindowLead | E::WindowLag) {
            1
        } else {
            parameters.len()
        };
        Ok(Self {
            parameters,
            required,
            bigint,
            display,
        })
    }

    fn mismatch(&self, window: &WindowExpression, children: &[Expression]) -> Error {
        let name = window.function_name();
        let parts = window
            .arguments
            .iter()
            .zip(children)
            .map(|(arg, child)| {
                let ty = expression_return_type(child).to_bytes();
                if !window.is_legacy_function_call && arg.has_name() {
                    byte_format!("\"{}\" := {ty}", arg.name)
                } else {
                    ty
                }
            })
            .collect::<Vec<_>>();
        let call = byte_format!("{name}({})", ByteString::join(&parts, b", "));
        let candidate = byte_format!("{name}{}", self.display);
        FunctionBinder::no_matching_signature(name, call, &[candidate])
    }
}

pub(super) fn bind_arguments(
    context: &ClientContext,
    kind: E,
    window: &WindowExpression,
    children: Vec<Expression>,
) -> Result<Vec<Expression>> {
    if kind == E::WindowAggregate {
        if window.has_ignore_nulls {
            return Err(Error::binder(
                "RESPECT/IGNORE NULLS is not supported for windowed aggregates",
            ));
        }
        return Ok(children);
    }
    let signature = Signature::for_window(kind)?;
    let name = window.function_name();
    let mismatch = || signature.mismatch(window, &children);
    let mut indices = vec![None; signature.parameters.len()];
    let mut positional = 0;
    for (index, arg) in window.arguments.iter().enumerate() {
        let slot = if !window.is_legacy_function_call && arg.has_name() {
            let Some(slot) = signature
                .parameters
                .iter()
                .position(|p| p.eq_ignore_ascii_case(&arg.name))
            else {
                return Err(mismatch());
            };
            if slot < positional {
                let value = children[index].to_string();
                return Err(Error::binder(byte_format!(
                    "Named argument '{value}' cannot be used for parameter \"{}\" because it has already been provided as a positional argument in function call to \"{name}\"",
                    arg.name
                )));
            }
            if indices[slot].is_some() {
                return Err(Error::binder(byte_format!(
                    "Duplicate named argument \"{}\" in function call to \"{name}\"",
                    arg.name
                )));
            }
            slot
        } else {
            if positional != index {
                let value = children[index].to_string();
                return Err(Error::binder(format!(
                    "Positional argument '{value}' cannot follow named arguments in function call."
                )));
            }
            if index >= indices.len() {
                return Err(mismatch());
            }
            positional += 1;
            index
        };
        if Some(slot) == signature.bigint
            && context
                .casts
                .implicit_cast_cost(&expression_return_type(&children[index]), &LogicalType::BIGINT)
                < 0
        {
            return Err(mismatch());
        }
        indices[slot] = Some(index);
    }
    if indices[..signature.required].iter().any(Option::is_none) {
        return Err(mismatch());
    }
    let error = if window.distinct {
        Some("DISTINCT is not implemented")
    } else if window.filter_expr.is_some() {
        Some("FILTER is not implemented")
    } else if !window.arg_orders.is_empty() && !roastedduck_parser::is_orderable_window_function(kind)? {
        Some("ORDER BY is not supported")
    } else if !window.arg_orders.is_empty()
        && window.exclude_clause != WindowExcludeMode::NoOther
        && !roastedduck_parser::is_excludable_window_function(kind)?
    {
        Some("EXCLUDE is not supported")
    } else if window.has_ignore_nulls && kind == E::WindowFill {
        Some("RESPECT/IGNORE NULLS is not supported")
    } else {
        None
    };
    if let Some(error) = error {
        return Err(Error::binder(byte_format!(
            "{error} for the window function \"{name}\""
        )));
    }
    while indices.last() == Some(&None) {
        indices.pop();
    }
    let mut input = children.into_iter().map(Some).collect::<Vec<_>>();
    let mut ordered = Vec::with_capacity(indices.len());
    for (slot, index) in indices.into_iter().enumerate() {
        let mut child = match index {
            Some(i) => input[i]
                .take()
                .ok_or_else(|| Error::internal("duplicate window argument"))?,
            // Only LEAD/LAG have optional parameters. A named default can
            // skip the offset, whose default is one.
            None => Expression::constant(Value::bigint(1)),
        };
        if Some(slot) == signature.bigint {
            child = add_cast_to_type(context, child, &LogicalType::BIGINT, false)?;
        }
        ordered.push(child);
    }
    Ok(ordered)
}
