//! roastedDuck's compatible implementation of the VSS extension: nearest-neighbor searches with
//! HNSW indexes.
//!
//! Pinned source: duckdb-vss 3685131eacaf0d467d430be5c4e5e7d1d483437a, as selected by DuckDB
//! 2.0.1. The bodies of the table macros are copied verbatim from
//! `src/hnsw/hnsw_index_macros.cpp`.
//! Copyright 2018-2025 Stichting DuckDB Foundation; MIT license in `LICENSE`.
//!
//! The index itself is `roastedduck_storage::index::hnsw`, over the graph of `roastedduck_hnsw`.

mod catalog;
mod join;
mod macros;
mod metadata;
mod optimize_expression;
mod optimize_scan;
mod row_set;
mod scan;
mod search;
mod target;

use std::sync::Arc;

use roastedduck_optimizer::OptimizerRule;

pub(crate) use catalog::execute_compact;
pub(crate) use metadata::{compact_pragma, index_info_schema, options};

pub(crate) const EXTENSION_NAME: &str = "vss";

pub(crate) fn register_catalog(system: &roastedduck_catalog::Catalog) -> roastedduck_common::Result<()> {
    macros::register_macros(system)?;
    system.register_table_functions(catalog::index_info_function())?;
    let mut scan = roastedduck_function::TableFunctionSet::new("hnsw_index_scan");
    scan.add(scan::scan_function());
    system.register_table_functions(scan)?;
    Ok(())
}

pub(crate) fn optimizer_rules() -> Vec<Arc<dyn OptimizerRule>> {
    vec![
        Arc::new(optimize_expression::ExpressionRule),
        Arc::new(optimize_scan::ScanRule),
        Arc::new(optimize_scan::TopKRule),
        Arc::new(join::JoinRule),
    ]
}
