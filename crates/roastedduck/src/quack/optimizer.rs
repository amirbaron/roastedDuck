//! What one plan may ask of a connection (`storage/quack_optimizer.cpp`).

use std::collections::HashMap;

use roastedduck_common::{Error, Result};
use roastedduck_optimizer::{Optimizer, OptimizerRule};
use roastedduck_planner::{LogicalKind, LogicalOperator};

use super::{instance, scan};
use crate::attached::DatabaseManager;

/// Refuses a plan in which a result that is still being fetched would keep another statement
/// on its connection from starting: a server runs one at a time for each of them.
#[derive(Debug)]
pub(crate) struct Rule;

impl OptimizerRule for Rule {
    fn name(&self) -> &'static str {
        "quack"
    }

    fn post_optimize(&self, optimizer: &mut Optimizer, plan: LogicalOperator) -> Result<LogicalOperator> {
        let mut uses = HashMap::new();
        count(&plan, &instance(optimizer.context())?.databases, &mut uses);
        if uses
            .values()
            .any(|uses| uses.scans > 0 && uses.scans + uses.inserts > 1)
        {
            return Err(Error::not_implemented(
                "Multiple streaming scans or streaming scans + CTAS / insert in the same query are not currently \
                 supported",
            ));
        }
        Ok(plan)
    }
}

#[derive(Default)]
struct Uses {
    scans: usize,
    inserts: usize,
}

/// Counts what `plan` does on each connection, by the id of the connection.
fn count(plan: &LogicalOperator, databases: &DatabaseManager, uses: &mut HashMap<String, Uses>) {
    let target = match &plan.kind {
        LogicalKind::Get(get) => {
            if let Some(connection) = scan::connection_of(get.bind_data.as_deref()) {
                uses.entry(connection.id().to_owned()).or_default().scans += 1;
            }
            None
        }
        LogicalKind::Insert(insert) => Some(&insert.catalog),
        LogicalKind::CreateTable(create) => Some(&create.catalog),
        _ => None,
    };
    if let Some(database) = target.and_then(|name| databases.get(name))
        && let Some(catalog) = database.quack()
    {
        uses.entry(catalog.connection().id().to_owned())
            .or_default()
            .inserts += 1;
    }
    for child in &plan.children {
        count(child, databases, uses);
    }
}
