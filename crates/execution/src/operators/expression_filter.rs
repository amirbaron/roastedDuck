//! Evaluation of expression filters pushed into table scans (DuckDB's
//! `ExpressionFilter`, executed by the scan through an `ExpressionExecutor`).

use std::sync::Arc;

use roastedduck_common::Result;
use roastedduck_optimizer::statistics_propagator::{check_scan_filter, DivisionSettings};
use roastedduck_planner::operator::ExpressionTableFilter;
use roastedduck_storage::TableFilter;
use roastedduck_storage::table_filter::ExpressionFilter;
use roastedduck_types::{DataChunk, SelectionVector, Vector};

use crate::ExpressionExecutor;

/// An expression filter that evaluates its predicate over the scanned column.
#[derive(Debug)]
pub struct ExecutableExpressionFilter {
    filter: ExpressionTableFilter,
    settings: DivisionSettings,
}

impl ExecutableExpressionFilter {
    /// The predicate, reading the column as `BOUND_REF #0`.
    pub(crate) fn expression(&self) -> &roastedduck_planner::Expression {
        &self.filter.expression
    }
}

impl ExpressionFilter for ExecutableExpressionFilter {
    fn select(&self, vector: &Vector, count: usize, sel: &mut Vec<u32>) -> Result<()> {
        if sel.is_empty() {
            return Ok(());
        }
        let input = if sel.len() == count && sel.iter().enumerate().all(|(i, &row)| row as usize == i) {
            vector.clone()
        } else {
            vector.slice(&SelectionVector::new(sel.clone()))
        };
        let chunk = DataChunk::new(vec![input], sel.len());
        let mut executor = ExpressionExecutor::new(vec![self.filter.expression.clone()]);
        let mut true_sel = Vec::new();
        executor.select(&chunk, &mut true_sel)?;
        let selected: Vec<u32> = true_sel.into_iter().map(|row| sel[row as usize]).collect();
        *sel = selected;
        Ok(())
    }

    fn check_statistics(
        &self,
        stats: &roastedduck_storage::statistics::BaseStatistics,
    ) -> roastedduck_storage::statistics::FilterPropagateResult {
        let result = self.filter.check_statistics(stats);
        if result == roastedduck_storage::statistics::FilterPropagateResult::NoPruningPossible {
            check_scan_filter(&self.filter.expression, stats, self.settings)
        } else {
            result
        }
    }

    fn can_throw(&self) -> bool {
        self.filter.can_throw()
    }

    fn contains_barrier(&self) -> bool {
        self.filter.contains_barrier()
    }

    fn checks_null(&self) -> bool {
        self.filter.checks_null()
    }

    fn to_sql(&self, column_name: &[u8]) -> roastedduck_common::ByteString {
        self.filter.to_sql(column_name)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Replaces the planner's expression filters in `filter` by executable ones.
pub fn bind_expression_filters(filter: TableFilter) -> TableFilter {
    bind_scan_filters(filter, DivisionSettings::default())
}

pub(crate) fn bind_scan_filters(filter: TableFilter, settings: DivisionSettings) -> TableFilter {
    let bind = |child| bind_scan_filters(child, settings);
    match filter {
        TableFilter::Expression(expression) => {
            match expression.as_any().downcast_ref::<ExpressionTableFilter>() {
                Some(planned) => TableFilter::Expression(Arc::new(ExecutableExpressionFilter {
                    filter: planned.clone(),
                    settings,
                })),
                None => TableFilter::Expression(expression),
            }
        }
        TableFilter::And(children) => TableFilter::And(children.into_iter().map(bind).collect()),
        TableFilter::Or(children) => TableFilter::Or(children.into_iter().map(bind).collect()),
        TableFilter::Optional(child) => TableFilter::Optional(child.map(|child| Box::new(bind(*child)))),
        TableFilter::StructExtract {
            child_index,
            child_name,
            child_filter,
        } => TableFilter::StructExtract {
            child_index,
            child_name,
            child_filter: Box::new(bind(*child_filter)),
        },
        other => other,
    }
}
