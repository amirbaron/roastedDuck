//! `debug_verification_mode = 'verify_functions'`: whether functions with default NULL
//! handling keep its contract (DuckDB's `VerifyNullHandling`).

use std::sync::atomic::{AtomicBool, Ordering};

use roastedduck_common::{Error, Result, byte_format};
use roastedduck_types::Vector;

use crate::NullHandling;

/// One setting for the process, as `DBConfigOptions::global_verification_mode` is.
static VERIFY_FUNCTIONS: AtomicBool = AtomicBool::new(false);

/// Switches the verification of function results on or off.
pub fn set_verify_functions(verify: bool) {
    VERIFY_FUNCTIONS.store(verify, Ordering::Relaxed);
}

/// Whether function results are verified.
pub fn verify_functions() -> bool {
    VERIFY_FUNCTIONS.load(Ordering::Relaxed)
}

/// A scalar function with default NULL handling returns NULL for any NULL argument.
pub fn verify_scalar_nulls(
    name: &[u8],
    null_handling: NullHandling,
    arguments: &[Vector],
    result: &Vector,
    count: usize,
) -> Result<()> {
    if null_handling != NullHandling::Default {
        return Ok(());
    }
    for row in 0..count {
        if arguments.iter().any(|argument| argument.is_null(row)) && !result.is_null(row) {
            return Err(Error::internal(byte_format!(
                "VerifyNullHandling failed for scalar function {name}: row {row} has a NULL argument but the \
                 result is not NULL - functions with default NULL handling should return NULL for any NULL input"
            )));
        }
    }
    Ok(())
}

/// An aggregate with default NULL handling returns NULL when no rows were aggregated.
pub fn verify_empty_aggregate(name: &[u8], null_handling: NullHandling, result: &Vector) -> Result<()> {
    if null_handling == NullHandling::Default && !result.is_null(0) {
        return Err(Error::internal(byte_format!(
            "VerifyNullHandling failed for aggregate function {name}: no rows were aggregated but the result is not \
             NULL - aggregates with default NULL handling should return NULL when no rows are aggregated"
        )));
    }
    Ok(())
}
