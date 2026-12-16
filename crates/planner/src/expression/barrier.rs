//! `__internal_barrier(x)` in plans (DuckDB 2.0.1's `ExpressionBarrier`,
//! `function/scalar/generic/barrier.cpp`): it returns `x`, but marks an expression whose
//! evaluation is observable from outside the query, because it may raise an error or has
//! side effects. The optimizer never moves a barred expression to where it would run on
//! rows the operators around it remove, and evaluates it after the filters next to it.

use super::{Expression, ExpressionKind, can_throw};

/// The barrier function's name (DuckDB's `BarrierFun::Name`).
pub const BARRIER_FUNCTION_NAME: &str = "__internal_barrier";

impl Expression {
    /// Whether this node is a barrier (`ExpressionBarrier::IsBarrier`).
    pub fn is_barrier(&self) -> bool {
        matches!(&self.kind, ExpressionKind::Function(function) if function.function.name == BARRIER_FUNCTION_NAME)
    }

    /// Whether the expression tree holds a barrier (`ExpressionBarrier::Contains`).
    pub fn contains_barrier(&self) -> bool {
        self.any(&Self::is_barrier)
    }

    /// Whether evaluating the expression is observable from outside the query, so that it
    /// is wrapped in a barrier before it enters a secure view (`ExpressionBarrier::Required`).
    pub fn barrier_required(&self) -> bool {
        can_throw(self) || self.is_volatile() || self.has_subquery()
    }
}
