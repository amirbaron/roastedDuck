//! What the plan around the scans of Postgres databases decides for them
//! (`postgres_optimizer.cpp`).
use roastedduck_common::Result;
use roastedduck_optimizer::{Optimizer, OptimizerRule};
use roastedduck_planner::operator::BoundLimitNode;
use roastedduck_planner::{LogicalKind, LogicalOperator};
use std::collections::HashMap;
use std::fmt::Write;
use std::sync::Arc;

use super::scan::ScanData;

#[derive(Debug)]
pub(crate) struct Rule;

impl OptimizerRule for Rule {
    fn name(&self) -> &'static str {
        "postgres_scan"
    }
    fn post_optimize(&self, _: &mut Optimizer, mut plan: LogicalOperator) -> Result<LogicalOperator> {
        push_limits(&mut plan);
        let mut scans = HashMap::new();
        count_scans(&plan, &mut scans);
        if !scans.is_empty() {
            choose_connections(&mut plan, &scans);
        }
        Ok(plan)
    }
}

fn scan_data(plan: &LogicalOperator) -> Option<&ScanData> {
    match &plan.kind {
        LogicalKind::Get(get) => ScanData::of(get.bind_data.as_deref()),
        _ => None,
    }
}

fn set_scan_data(plan: &mut LogicalOperator, data: ScanData) {
    if let LogicalKind::Get(get) = &mut plan.kind {
        get.bind_data = Some(Arc::new(data));
    }
}

/// The database of a scan, by the address of its catalog.
fn database(data: &ScanData) -> usize {
    Arc::as_ptr(&data.catalog).addr()
}

/// The number of scans of each database.
fn count_scans(plan: &LogicalOperator, scans: &mut HashMap<usize, usize>) {
    if let Some(data) = scan_data(plan) {
        *scans.entry(database(data)).or_default() += 1;
    }
    for child in &plan.children {
        count_scans(child, scans);
    }
}

/// The only scan of a database can stream its rows from the connection of the transaction.
/// Several ones cannot share it: they use other connections, or read all rows first.
fn choose_connections(plan: &mut LogicalOperator, scans: &HashMap<usize, usize>) {
    if let Some(data) = scan_data(plan) {
        let several = scans.get(&database(data)).is_some_and(|count| *count > 1);
        let parallel = data.max_threads > 1 && data.read_only;
        let data = data.with_connection(several && !parallel, !several || !parallel);
        set_scan_data(plan, data);
    }
    for child in &mut plan.children {
        choose_connections(child, scans);
    }
}

fn push_limits(plan: &mut LogicalOperator) {
    if let Some(clause) = limit_clause(plan)
        && let Some(child) = plan.children.first_mut()
        && set_limit(child, &clause)
    {
        *plan = plan.children.remove(0);
        return;
    }
    for child in &mut plan.children {
        push_limits(child);
    }
}

/// The clause for a LIMIT and OFFSET that are constants.
fn limit_clause(plan: &LogicalOperator) -> Option<String> {
    let LogicalKind::Limit { limit, offset, .. } = &plan.kind else {
        return None;
    };
    let mut clause = String::new();
    for (keyword, value) in [("LIMIT", limit), ("OFFSET", offset)] {
        match value {
            BoundLimitNode::Unset => {}
            BoundLimitNode::ConstantValue(rows) => {
                let _ = write!(clause, " {keyword} {rows}");
            }
            _ => return None,
        }
    }
    (!clause.is_empty()).then_some(clause)
}

/// Gives the clause to the scan of which `plan` is a projection.
fn set_limit(plan: &mut LogicalOperator, clause: &str) -> bool {
    if matches!(plan.kind, LogicalKind::Projection { .. }) {
        return plan
            .children
            .first_mut()
            .is_some_and(|child| set_limit(child, clause));
    }
    let Some(data) = scan_data(plan).filter(|data| !data.options.is_command) else {
        return false;
    };
    let data = data.with_limit(clause);
    set_scan_data(plan, data);
    true
}
