//! Holistic aggregates (DuckDB's `core_functions/aggregate/holistic`): aggregates that need
//! all of their input, such as quantiles and the mode.

pub mod approx_quantile;
pub mod approx_top_k;
mod frame;
pub mod lttb;
pub mod mode;
pub mod quantile;
pub mod reservoir_quantile;
pub(crate) mod tdigest;
