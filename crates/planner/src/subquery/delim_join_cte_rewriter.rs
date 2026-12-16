//! Rewriting decorrelated delim joins into materialized CTEs (DuckDB 2.0.1's
//! `planner/subquery/delim_join_cte_rewriter.cpp`).

use roastedduck_common::Result;

use crate::binder::Binder;
use crate::operator::LogicalOperator;

/// DuckDB's `DelimJoinCTERewriter::Rewrite`. Not ported yet: plans keep their delim joins.
#[allow(
    clippy::unnecessary_wraps,
    reason = "the port's signature; the rewriter can fail"
)]
pub(crate) fn rewrite(_binder: &Binder, _plan: &mut LogicalOperator) -> Result<()> {
    Ok(())
}
