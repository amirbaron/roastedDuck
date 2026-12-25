//! `printf` and `format` (DuckDB's `printf.cpp`), on a port of the bundled `{fmt}` 6
//! fork: `printf` interprets C-style `%` conversions and `format` Python-style `{}`
//! fields, both with DuckDB's thousands-separator extensions.

mod grisu;
mod parse;
mod writer;

use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_function::{BindInput, FunctionData, ScalarFunction, ScalarFunctionSet};
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, Vector};

use self::parse::Arg;
use crate::scalar::executor::{Input, ScalarOutput, Str, StrOut, addressable};

/// DuckDB's `BindPrintfFunction`: each argument is cast to one of the types `{fmt}`
/// formats natively.
#[allow(clippy::unnecessary_wraps, reason = "the signature of a bind callback")]
fn bind_printf(
    function: &mut ScalarFunction,
    input: &BindInput<'_>,
) -> Result<Option<Arc<dyn FunctionData>>> {
    function.arguments.truncate(1);
    for ty in &input.argument_types[1..] {
        use LogicalTypeId as L;
        function.arguments.push(match ty.id() {
            L::Boolean => LogicalType::BOOLEAN,
            L::TinyInt | L::SmallInt | L::Integer | L::BigInt => LogicalType::BIGINT,
            L::UTinyInt | L::USmallInt | L::UInteger | L::UBigInt => LogicalType::UBIGINT,
            L::HugeInt => LogicalType::HUGEINT,
            L::UHugeInt => LogicalType::UHUGEINT,
            L::Float | L::Double | L::Decimal => LogicalType::DOUBLE,
            L::Unknown => LogicalType::ANY,
            _ => LogicalType::VARCHAR,
        });
    }
    Ok(None)
}

/// The rows of one argument.
enum Column<'a> {
    Bool(Input<'a, bool>),
    LongLong(Input<'a, i64>),
    ULongLong(Input<'a, u64>),
    Int128(Input<'a, i128>),
    UInt128(Input<'a, u128>),
    Double(Input<'a, f64>),
    Str(Input<'a, Str>),
}

impl<'a> Column<'a> {
    fn new(column: &'a Vector) -> Result<Self> {
        Ok(match column.logical_type().id() {
            LogicalTypeId::Boolean => Self::Bool(Input::new(column)),
            LogicalTypeId::BigInt => Self::LongLong(Input::new(column)),
            LogicalTypeId::UBigInt => Self::ULongLong(Input::new(column)),
            LogicalTypeId::HugeInt => Self::Int128(Input::new(column)),
            LogicalTypeId::UHugeInt => Self::UInt128(Input::new(column)),
            LogicalTypeId::Double => Self::Double(Input::new(column)),
            LogicalTypeId::Varchar => Self::Str(Input::new(column)),
            _ => return Err(Error::internal("Unexpected type for printf format")),
        })
    }

    /// The `{fmt}` argument in row `row`; `None` if it is NULL.
    fn argument(&self, row: usize) -> Option<Arg<'a>> {
        match self {
            Self::Bool(input) => input.get(row).map(Arg::Bool),
            Self::LongLong(input) => input.get(row).map(Arg::LongLong),
            Self::ULongLong(input) => input.get(row).map(Arg::ULongLong),
            Self::Int128(input) => input.get(row).map(Arg::Int128),
            Self::UInt128(input) => input.get(row).map(Arg::UInt128),
            Self::Double(input) => input.get(row).map(Arg::Double),
            Self::Str(input) => input.get(row).map(Arg::Str),
        }
    }
}

/// Appends the formatted arguments to a string.
type Format = fn(&[u8], &[Arg<'_>], &mut Vec<u8>) -> Result<()>;

/// DuckDB's `PrintfFunction`: a constant NULL argument makes the result NULL; otherwise
/// rows with a NULL argument are NULL.
fn printf_rows(args: &DataChunk, result: &mut Vector, run: Format) -> Result<()> {
    let count = args.len();
    let columns: Vec<_> = args
        .columns()
        .iter()
        .map(|column| addressable(column, count))
        .collect();
    if columns
        .iter()
        .any(|column| column.is_constant() && column.is_null(0))
    {
        *result = Vector::constant_null(LogicalType::VARCHAR);
        return Ok(());
    }
    let constant = columns.iter().all(|column| column.is_constant());
    let rows = if constant { 1 } else { count };
    let formats = Input::<Str>::new(&columns[0]);
    let inputs: Vec<_> = columns[1..]
        .iter()
        .map(|column| Column::new(column))
        .collect::<Result<_>>()?;
    let mut arguments = Vec::with_capacity(inputs.len());
    let mut formatted = Vec::new();
    StrOut::write(result, rows, |row, out| {
        let Some(format) = formats.get(row) else {
            return Ok(false);
        };
        arguments.clear();
        for input in &inputs {
            let Some(argument) = input.argument(row) else {
                return Ok(false);
            };
            arguments.push(argument);
        }
        formatted.clear();
        run(format, &arguments, &mut formatted)?;
        if std::str::from_utf8(&formatted).is_err() {
            return Err(Error::invalid_input(format!(
                "Invalid UTF8 produced by format string \"{}\" - note that %c writes a single byte, use chr(...) to \
                 write a Unicode code point",
                String::from_utf8_lossy(format)
            )));
        }
        out.extend_from_slice(&formatted);
        Ok(true)
    })?;
    if constant {
        result.make_constant();
    }
    Ok(())
}

fn printf_set(name: &'static str, run: Format) -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        name,
        vec![LogicalType::VARCHAR],
        LogicalType::VARCHAR,
        move |args, _, result| printf_rows(args, result, run),
    )
    .with_bind(bind_printf);
    function.varargs = Some(LogicalType::ANY);
    let mut set = ScalarFunctionSet::new(name);
    set.add(function);
    set
}

/// `printf(format, ...)`.
pub fn printf_functions() -> ScalarFunctionSet {
    printf_set("printf", parse::sprintf).fallible()
}

/// `format(format, ...)`.
pub fn format_functions() -> ScalarFunctionSet {
    printf_set("format", parse::format).fallible()
}
