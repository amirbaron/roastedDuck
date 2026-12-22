//! roastedDuck's implementation of duckdb-fts 623ee80e, the version of DuckDB 2.0.1.
//!
//! An index is a schema of ordinary tables, views and macros. The templates in `sql/` are the
//! extension's own, so either engine can use and maintain an index the other one made.
//! Copyright 2018-2025 Stichting DuckDB Foundation; MIT license in `LICENSE`.

mod builder;
mod maintenance;
mod names;
mod near;
mod pattern;
mod pragma;
mod template;
mod tokenizer;
mod unicode_data;

use roastedduck_common::Result;
use roastedduck_function::{FunctionState, ScalarFunction, ScalarFunctionSet};
use roastedduck_functions::scalar::executor::{Str, StrOut, binary};
use roastedduck_types::{DataChunk, LogicalType, Vector};

pub(crate) use pragma::{is_pragma, pragma_functions, pragma_query};

fn stem(args: &DataChunk, _: &mut FunctionState, result: &mut Vector) -> Result<()> {
    binary::<Str, Str, StrOut>(args, result, |input, algorithm, out| {
        out.extend_from_slice(&roastedduck_snowball::stem(input, algorithm)?);
        Ok(true)
    })
}

pub(crate) fn scalar_functions() -> Vec<ScalarFunctionSet> {
    let stem = ScalarFunction::new("stem", vec![LogicalType::VARCHAR; 2], LogicalType::VARCHAR, stem);
    [stem, tokenizer::function(), pattern::function(), near::function()]
        .into_iter()
        .map(|function| {
            let mut set = ScalarFunctionSet::new(function.name.clone());
            set.add(function);
            set
        })
        .collect()
}
