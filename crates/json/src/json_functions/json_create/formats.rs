//! Per-COPY date and timestamp formats. Bind the catalog's strftime once
//! for each temporal representation, including the connection's ICU casts.

use std::any::Any;
use std::sync::Arc;

use roastedduck_catalog::{CatalogType, EntryKind};
use roastedduck_common::{Error, Result};
use roastedduck_function::cast::CastFunctionSet;
use roastedduck_function::{
    BindInput, FunctionData, FunctionState, NullHandling, ScalarFunction, ScalarFunctionSet,
};
use roastedduck_planner::function_binder::FunctionBinder;
use roastedduck_planner::{ClientContext, Expression, ExpressionKind};
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, Value, Vector};

use super::{cast, context_casts, get_json_type, to_json_internal};
use crate::json_executors::local_arena;
use crate::json_type;

const NAME: &str = "__internal_json_copy_to_json";

#[derive(Debug)]
struct Formatter {
    ty: LogicalType,
    function: ScalarFunction,
    bind: Option<Arc<dyn FunctionData>>,
    pattern: Value,
}

#[derive(Default, Debug)]
pub(super) struct Formats(Vec<Formatter>);

impl Formats {
    pub(super) fn bind(input: &BindInput<'_>) -> Result<Self> {
        let mut result = Self::default();
        for (index, types) in [
            (1, &[LogicalType::DATE][..]),
            (
                2,
                &[
                    LogicalType::TIMESTAMP,
                    LogicalType::TIMESTAMP_NS,
                    LogicalType::TIMESTAMP_TZ,
                    LogicalType::TIMESTAMP_TZ_NS,
                ][..],
            ),
        ] {
            let Some(pattern) = input.constant_argument(index)? else {
                return Err(Error::binder("JSON COPY formats must be constant expressions"));
            };
            if pattern.is_null() || pattern.as_bytes() == Some(b"") {
                continue;
            }
            let context = input
                .binder
                .and_then(|b| b.downcast_ref::<ClientContext>())
                .ok_or_else(|| Error::internal("JSON COPY format without a client context"))?;
            let entry = context
                .get_entry(
                    "system",
                    &roastedduck_ast::SchemaKey::main(),
                    CatalogType::ScalarFunction,
                    "strftime",
                    false,
                )?
                .ok_or_else(|| Error::internal("Missing strftime function"))?;
            let EntryKind::ScalarFunction(set) = &entry.entry.kind else {
                return Err(Error::internal("Expected a scalar strftime function"));
            };
            let binder = FunctionBinder::new(context);
            for ty in types {
                let function = set
                    .functions
                    .iter()
                    .find(|f| f.arguments == [ty.clone(), LogicalType::VARCHAR])
                    .ok_or_else(|| Error::internal(format!("Missing strftime overload for {ty}")))?;
                let args = vec![
                    Expression::reference("", ty.clone(), 0),
                    Expression::constant(pattern.clone()),
                ];
                let bound = binder.bind_scalar_overload(function.clone(), args, false)?;
                let ExpressionKind::Function(call) = bound.kind else {
                    return Err(Error::internal("Expected a bound strftime expression"));
                };
                result.0.push(Formatter {
                    ty: ty.clone(),
                    function: call.function,
                    bind: call.bind_info,
                    pattern: pattern.clone(),
                });
            }
        }
        Ok(result)
    }

    pub(super) fn apply(
        &self,
        casts: &CastFunctionSet,
        input: &Vector,
        count: usize,
    ) -> Result<Option<Vector>> {
        let id = match input.logical_type().id() {
            LogicalTypeId::TimestampSec | LogicalTypeId::TimestampMs => LogicalTypeId::Timestamp,
            id => id,
        };
        let Some(format) = self.0.iter().find(|f| f.ty.id() == id) else {
            return Ok(None);
        };
        let values = if input.logical_type().id() == id {
            input.clone()
        } else {
            cast(casts, input, &format.ty, count)?
        };
        let args = DataChunk::new(vec![values, Vector::constant(&format.pattern)?], count);
        let mut state = FunctionState {
            bind_data: format.bind.clone(),
            ..FunctionState::default()
        };
        let mut result = Vector::flat(LogicalType::VARCHAR, count.max(1));
        (format.function.kernel)(&args, &mut state, &mut result)?;
        Ok(Some(result))
    }
}

#[derive(Debug)]
struct CopyData {
    casts: Arc<CastFunctionSet>,
    formats: Formats,
}

impl FunctionData for CopyData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn write_rows(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let bind = state.bind_data.clone();
    let data = bind
        .as_ref()
        .and_then(|b| b.as_any().downcast_ref::<CopyData>())
        .ok_or_else(|| Error::internal("Missing JSON COPY bind data"))?;
    to_json_internal(
        &data.casts,
        args.column(0),
        args.len(),
        result,
        local_arena(state),
        Some(&data.formats),
    )
}

pub(crate) fn writer() -> ScalarFunction {
    let mut function = ScalarFunction::new(
        NAME,
        vec![LogicalType::ANY, LogicalType::VARCHAR, LogicalType::VARCHAR],
        json_type(),
        write_rows,
    )
    .with_bind(|function, input| {
        function.arguments[0] = get_json_type(&input.argument_types[0])?;
        Ok(Some(Arc::new(CopyData {
            casts: context_casts(input),
            formats: Formats::bind(input)?,
        })))
    })
    .fallible();
    function.null_handling = NullHandling::Special;
    function
}

/// Only the COPY binder can construct the formatted payload expression.
pub(crate) fn catalog_entry() -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new(NAME);
    set.add(writer().with_bind(|_, _| Err(Error::binder(format!("{NAME} is for internal use only")))));
    set
}
