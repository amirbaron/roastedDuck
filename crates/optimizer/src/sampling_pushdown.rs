//! Pushing SYSTEM samples into unfiltered table scans (DuckDB's `SamplingPushdown`).

use roastedduck_ast::SampleMethod;
use roastedduck_common::Result;
use roastedduck_planner::{BoundLimitNode, LogicalKind, LogicalOperator};

use crate::optimizer::Optimizer;

pub fn push_down_sampling(optimizer: &Optimizer, op: &mut LogicalOperator) -> Result<()> {
    let pushable = match (&op.kind, op.children.as_slice()) {
        (LogicalKind::Sample { sample_options }, [child]) => {
            sample_options.method == SampleMethod::SystemSample
                && matches!(&child.kind, LogicalKind::Get(get) if get.is_native_table()
                    && get.table_filters.is_empty() && get.dynamic_filters.is_none())
                && child.children.is_empty()
        }
        _ => false,
    };
    if pushable && let Some(mut child) = op.children.pop() {
        let LogicalKind::Sample { mut sample_options } =
            std::mem::replace(&mut op.kind, LogicalKind::CrossProduct)
        else {
            unreachable!()
        };
        let limit = if sample_options.is_percentage {
            None
        } else {
            sample_options.seed.get_or_insert_with(|| {
                u64::from(
                    optimizer
                        .context()
                        .function_client
                        .random_engine()
                        .next_random_integer(),
                )
            });
            Some(sample_options.set_system_row_rate(child.estimate_cardinality())?)
        };
        let LogicalKind::Get(scan) = &mut child.kind else {
            unreachable!()
        };
        scan.sample_options = Some(sample_options);
        if let Some(rows) = limit {
            op.kind = LogicalKind::Limit {
                limit: BoundLimitNode::ConstantValue(rows),
                offset: BoundLimitNode::Unset,
                unpruned_offset: None,
            };
            op.children.push(child);
        } else {
            *op = child;
        }
    }
    for child in &mut op.children {
        push_down_sampling(optimizer, child)?;
    }
    Ok(())
}
