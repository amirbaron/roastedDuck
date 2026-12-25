//! Inserts of catalogs that have an operator of their own for them.

use std::sync::Arc;

use roastedduck_catalog::Transaction;
use roastedduck_function::FunctionClient;

use super::SinkOrder;
use crate::operator::PhysicalRef;

/// What the operator of an INSERT into another system gets.
#[derive(Debug)]
pub struct RemoteInsertInput {
    /// The rows to insert, with a column for each of the table.
    pub rows: PhysicalRef,
    /// The order the rows have to arrive in.
    pub order: SinkOrder,
    pub client: Arc<FunctionClient>,
    pub transaction: Arc<Transaction>,
}

/// Makes the operator (`Catalog::PlanInsert` and `Catalog::PlanCreateTableAs`).
/// [`roastedduck_catalog::backend::TableBackend::insert_plan`] hands it over as `Any`.
pub struct RemoteInsertPlan(pub Box<dyn FnOnce(RemoteInsertInput) -> PhysicalRef + Send + Sync>);

impl std::fmt::Debug for RemoteInsertPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RemoteInsertPlan")
    }
}
