//! Decorrelation of subqueries (DuckDB 2.0.1's `planner/subquery`): the dependent joins the
//! binder plans for correlated subqueries, LATERAL joins and row triggers are flattened
//! into delim joins over duplicate-eliminated scans, which the delim-join CTE rewriter then
//! turns into materialized CTEs.

mod delim_join_cte_rewriter;
mod flatten_dependent_join;
mod pair_dependent_full_outer_join;
mod pair_dependent_join;
mod rewrite_correlated_expressions;

pub use flatten_dependent_join::decorrelate_independent;
pub(crate) use flatten_dependent_join::{create_identity_projection, row_number};
pub(crate) use pair_dependent_join::try_rewrite_pair_dependent_join_condition;
