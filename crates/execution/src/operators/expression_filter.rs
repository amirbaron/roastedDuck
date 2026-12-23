//! Evaluation of expression filters pushed into table scans (DuckDB's
//! `ExpressionFilter`, executed by the scan through an `ExpressionExecutor`).

use std::sync::{Arc, Mutex, PoisonError};
use std::thread::ThreadId;

use roastedduck_common::Result;
use roastedduck_optimizer::statistics_propagator::{DivisionSettings, check_scan_filter};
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
    /// The executor of each scanning thread that is not in use (`ExpressionFilterState`): it
    /// remembers the results for the dictionary its last vector came from.
    executors: Mutex<Vec<(ThreadId, ExpressionExecutor)>>,
}

impl ExecutableExpressionFilter {
    /// The predicate, reading the column as `BOUND_REF #0`.
    pub(crate) fn expression(&self) -> &roastedduck_planner::Expression {
        &self.filter.expression
    }

    /// The executor this thread used last, or a new one.
    fn take_executor(&self) -> ExpressionExecutor {
        let thread = std::thread::current().id();
        let mut executors = self.executors.lock().unwrap_or_else(PoisonError::into_inner);
        let known = executors.iter().position(|(owner, _)| *owner == thread);
        match known.map(|index| executors.swap_remove(index)) {
            Some((_, executor)) => executor,
            None => ExpressionExecutor::new(vec![self.filter.expression.clone()]),
        }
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
        let mut executor = self.take_executor();
        let mut true_sel = Vec::new();
        executor.select(&chunk, &mut true_sel)?;
        self.executors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((std::thread::current().id(), executor));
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
            check_scan_filter(
                &self.filter.expression,
                std::slice::from_ref(stats),
                self.settings,
            )
        } else {
            result
        }
    }

    fn index_comparison(&self) -> Option<(roastedduck_types::compare::CompareOp, roastedduck_types::Value)> {
        self.filter.index_comparison()
    }

    fn bound_predicate(&self) -> Option<&dyn std::any::Any> {
        Some(&self.filter.expression)
    }

    fn can_throw(&self) -> bool {
        self.filter.can_throw()
    }

    fn contains_barrier(&self) -> bool {
        self.filter.contains_barrier()
    }

    fn direct_null_check(&self) -> bool {
        self.filter.direct_null_check()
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
                    executors: Mutex::default(),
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

/// A comparison between several columns can be tested at row-group
/// granularity without replacing the real filter that consumes the scan.
#[derive(Debug)]
struct MultiColumnFilter {
    expr: roastedduck_planner::Expression,
    columns: Vec<usize>,
    settings: DivisionSettings,
}

impl roastedduck_storage::table_filter::RowGroupFilter for MultiColumnFilter {
    fn columns(&self) -> &[usize] {
        &self.columns
    }

    fn can_skip(&self, stats: &[roastedduck_storage::statistics::BaseStatistics]) -> bool {
        use roastedduck_storage::statistics::FilterPropagateResult as Prune;
        matches!(
            check_scan_filter(&self.expr, stats, self.settings),
            Prune::FilterAlwaysFalse | Prune::FilterFalseOrNull
        )
    }
}

pub(crate) fn add_row_group_filters(
    op: &mut roastedduck_planner::LogicalOperator,
    client: &roastedduck_planner::ClientContext,
) {
    use roastedduck_planner::{Expression, ExpressionKind, LogicalKind};
    fn remap(expr: &mut Expression, projection: &[u64], columns: &mut Vec<usize>) -> Option<()> {
        if let ExpressionKind::Reference(r) = &mut expr.kind {
            let index = r.index as usize;
            let source = if projection.is_empty() {
                index
            } else {
                *projection.get(index)? as usize
            };
            let slot = columns.iter().position(|&c| c == source).unwrap_or_else(|| {
                columns.push(source);
                columns.len() - 1
            });
            r.index = slot as u64;
            return Some(());
        }
        expr.try_for_each_child_mut(|child| remap(child, projection, columns).ok_or(()))
            .ok()
    }
    if !matches!(op.kind, LogicalKind::Filter { .. })
        || op.expressions.iter().any(|e| {
            e.contains_barrier() || !e.is_consistent() || roastedduck_planner::expression::can_throw(e)
        })
    {
        return;
    }
    let [child] = op.children.as_mut_slice() else {
        return;
    };
    let LogicalKind::Get(get) = &mut child.kind else {
        return;
    };
    if !get.is_native_table() || get.sample_options.is_some() {
        return;
    }
    for expr in &op.expressions {
        if !matches!(
            expr.kind,
            ExpressionKind::Comparison(_) | ExpressionKind::Conjunction(_) | ExpressionKind::Between(_)
        ) {
            continue;
        }
        let mut expr = expr.clone();
        let mut columns = Vec::new();
        if remap(&mut expr, &get.projection_ids, &mut columns).is_none()
            || columns.len() < 2
            || columns.iter().any(|&i| {
                get.column_ids
                    .get(i)
                    .is_none_or(|id| id.index >= get.returned_types.len() as u64 || id.is_pushdown_extract())
            })
        {
            continue;
        }
        get.table_filters
            .row_group_filters
            .push(Arc::new(MultiColumnFilter {
                expr,
                columns,
                settings: DivisionSettings::from_client(client),
            }));
    }
}
