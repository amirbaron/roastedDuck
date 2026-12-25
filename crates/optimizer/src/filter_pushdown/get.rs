//! Filter pushdown into table scans (DuckDB's `pushdown_get.cpp`): comparisons of
//! columns with constants become table filters that the scan applies (and uses to skip
//! row groups by their statistics).

use roastedduck_ast::ExpressionType;
use roastedduck_common::Result;
use roastedduck_planner::operator::{COLUMN_IDENTIFIER_ROW_ID, LogicalGet};
use roastedduck_planner::{Expression, ExpressionKind, LogicalKind, LogicalOperator};

use super::{Filter, FilterPushdown, empty_result};
use crate::expression_util::can_throw;
use crate::filter_combiner::{FilterPushdownResult, FilterResult, try_pushdown_generic_expression};
use crate::in_clause_rewriter::has_rewritable_in_clause;

/// Whether a scan applies table filters itself (DuckDB's `TableFunction::filter_pushdown`):
/// base table scans and table functions that take filters do.
pub fn supports_filter_pushdown(get: &LogicalGet) -> bool {
    get.is_native_table() || (get.function.filter_pushdown && get.function.pushdown_filters.is_some())
}

/// Renames column references to scanned columns back to the scan's column names
/// (DuckDB's `NormalizeColumnRefAliases`).
fn normalize_column_ref_aliases(expression: &mut Expression, get: &LogicalGet) {
    if let ExpressionKind::ColumnRef(column) = &expression.kind {
        let binding = column.binding;
        if binding.table_index != get.table_index {
            return;
        }
        let Some(column) = get.column_ids.get(binding.column_index as usize) else {
            return;
        };
        if column.index == COLUMN_IDENTIFIER_ROW_ID {
            expression.alias = "rowid".into();
        } else {
            let name = column.name(get.column_name(column));
            if !name.is_empty() {
                expression.alias = name;
            }
        }
        return;
    }
    expression.for_each_child_mut(|child| normalize_column_ref_aliases(child, get));
}

/// Replaces the references to columns of `get` whose value `known` holds (by binding
/// position) with constants (`ConvertKnownColRefToConstants`).
fn convert_known_columns(
    expression: &mut Expression,
    known: &[Option<roastedduck_types::Value>],
    table_index: u64,
) {
    if let ExpressionKind::ColumnRef(column) = &expression.kind {
        if column.binding.table_index != table_index {
            return;
        }
        if let Some(Some(value)) = usize::try_from(column.binding.column_index)
            .ok()
            .and_then(|index| known.get(index))
        {
            *expression = Expression::constant(value.clone());
        }
        return;
    }
    expression.for_each_child_mut(|child| convert_known_columns(child, known, table_index));
}

impl FilterPushdown<'_> {
    /// `MultiFileComplexFilterPushdown` (`HivePartitioning::ApplyFiltersToFileList`): the
    /// files for which a filter on columns their paths determine is false are pruned, and
    /// such filters are dropped; the others remain.
    fn pushdown_file_filters(&mut self, get: &mut LogicalGet) -> Result<()> {
        let (Some(pushdown), Some(bind_data)) =
            (get.function.file_filter_pushdown.clone(), get.bind_data.clone())
        else {
            return Ok(());
        };
        if self.filters.is_empty() {
            return Ok(());
        }
        let Some(files) = (pushdown.files)(bind_data.as_ref()) else {
            return Ok(());
        };
        // Expressions address scanned positions. File bindings address source columns.
        // SQL aliases in get.names can hide or shadow partition and filename columns.
        let column_map: Vec<_> = get
            .column_ids
            .iter()
            .enumerate()
            .filter_map(|(position, column)| {
                let index = usize::try_from(column.index).ok()?;
                Some((index, position, get.returned_types.get(index)?))
            })
            .collect();
        let mut kept_files = Vec::new();
        let mut preserved = vec![false; self.filters.len()];
        let mut applied = vec![false; self.filters.len()];
        let mut file_filters = String::new();
        for (file_index, path) in files.iter().enumerate() {
            let mut known = vec![None; get.column_ids.len()];
            for &(index, position, ty) in &column_map {
                known[position] = (pushdown.known_value)(bind_data.as_ref(), path, index, ty)?;
            }
            let mut prune = false;
            for (index, filter) in self.filters.iter().enumerate() {
                let mut copy = filter.filter.clone();
                convert_known_columns(&mut copy, &known, get.table_index);
                let value = (copy.is_scalar() && copy.is_foldable())
                    .then(|| crate::expression_util::try_evaluate_scalar(self.optimizer.context(), &copy))
                    .flatten();
                match value {
                    None => preserved[index] = true,
                    Some(value) => {
                        if value.is_null() || !value.as_bool().unwrap_or(false) {
                            prune = true;
                            if !applied[index] {
                                file_filters.push_str(&filter.filter.to_string());
                                applied[index] = true;
                            }
                        }
                    }
                }
            }
            if !prune {
                kept_files.push(file_index);
            }
        }
        // Retain even an empty predicate set when every filter must stay
        // above the scan. None means the source cannot be reconstructed.
        if get.file_filters.total_files.is_none() {
            get.file_filters.expressions = Some(Vec::new());
        }
        for (filter, &keep) in self.filters.iter().zip(&preserved) {
            if keep || get.file_filters.expressions.is_none() {
                continue;
            }
            let mut predicate = filter.filter.clone();
            if retain_file_bindings(&mut predicate, get) {
                if let Some(filters) = &mut get.file_filters.expressions {
                    filters.push(predicate);
                }
            } else {
                get.file_filters.expressions = None;
                break;
            }
        }
        get.file_filters.filters.push_str(&file_filters);
        get.file_filters.total_files = Some(files.len() as u64);
        get.file_filters.filtered_files = Some(kept_files.len() as u64);
        let mut index = 0;
        self.filters.retain(|_| {
            let keep = preserved[index];
            index += 1;
            keep
        });
        if kept_files.len() != files.len() {
            get.bind_data = Some((pushdown.with_files)(bind_data.as_ref(), &kept_files)?);
        }
        Ok(())
    }

    /// Lets the function take out the filters it applies itself (`pushdown_complex_filter`).
    fn offer_complex_filters(&mut self, get: &mut LogicalGet) -> Result<()> {
        let (Some(pushdown), Some(bind_data)) = (&get.function.pushdown_complex_filter, &get.bind_data)
        else {
            return Ok(());
        };
        let column_ids: Vec<u64> = get.column_ids.iter().map(|column| column.index).collect();
        let mut expressions: Vec<Expression> =
            std::mem::take(&mut self.filters).into_iter().map(|filter| filter.filter).collect();
        let applied = pushdown(bind_data.as_ref(), &column_ids, &mut expressions)?;
        self.filters = expressions.into_iter().map(Filter::new).collect();
        if applied.is_some() {
            get.bind_data = applied;
        }
        Ok(())
    }

    pub(super) fn pushdown_get(&mut self, mut op: LogicalOperator) -> Result<LogicalOperator> {
        let LogicalKind::Get(get) = &mut op.kind else {
            return self.finish_pushdown(op);
        };
        for filter in &mut self.filters {
            normalize_column_ref_aliases(&mut filter.filter, get);
        }
        // The filters with a barrier are held back: they may only enter the scan if every
        // other filter does, since a filter that remains on top of the scan runs after them.
        let (mut barrier_filters, others): (Vec<Filter>, Vec<Filter>) =
            std::mem::take(&mut self.filters).into_iter().partition(|filter| filter.has_barrier);
        self.filters = others;
        if get.function.file_filter_pushdown.is_some() {
            self.pushdown_file_filters(get)?;
            if self.filters.is_empty() {
                self.filters.append(&mut barrier_filters);
                return Ok(self.push_final_filters(op));
            }
        }
        if get.function.pushdown_complex_filter.is_some() && get.ordinality_index.is_none() {
            self.offer_complex_filters(get)?;
            if self.filters.is_empty() {
                self.filters.append(&mut barrier_filters);
                return Ok(self.push_final_filters(op));
            }
        }
        let LogicalKind::Get(get) = &mut op.kind else {
            self.filters.append(&mut barrier_filters);
            return self.finish_pushdown(op);
        };
        if !get.table_filters.is_empty() || !supports_filter_pushdown(get) {
            self.filters.append(&mut barrier_filters);
            return self.finish_pushdown(op);
        }
        if self.push_filters()? == FilterResult::Unsatisfiable {
            return empty_result(op);
        }
        let LogicalKind::Get(get) = &mut op.kind else {
            return self.finish_pushdown(op);
        };
        let mut pushdown_results = Vec::new();
        let supported = |position, filter: &roastedduck_storage::TableFilter| {
            crate::filter_combiner::supports_table_filter(get, position, filter)
        };
        get.table_filters =
            self.combiner
                .generate_table_scan_filters(&get.column_ids, &mut pushdown_results, &supported)?;
        self.generate_filters();
        while pushdown_results.len() < self.filters.len() {
            pushdown_results.push(FilterPushdownResult::NoPushdown);
        }
        // Filters that did not become specialized table filters are pushed as expression
        // filters if they read a single column.
        let mut index = 0;
        while index < self.filters.len() {
            if pushdown_results[index] != FilterPushdownResult::NoPushdown {
                index += 1;
                continue;
            }
            let expression = &self.filters[index].filter;
            // An IN list the IN clause rewriter turns into a hash join stays in the plan, and
            // so does one that can throw (a scan does not short-circuit). A filter that can
            // throw enters the scan only if it is the only one.
            let in_list_stays = expression.expression_type == ExpressionType::CompareIn
                && (can_throw(expression) || has_rewritable_in_clause(expression));
            let throws_among_others = can_throw(expression) && self.filters.len() > 1;
            if expression.is_volatile() || in_list_stays || throws_among_others {
                index += 1;
                continue;
            }
            let LogicalKind::Get(get) = &mut op.kind else {
                break;
            };
            if try_pushdown_generic_expression(get, expression) == FilterPushdownResult::PushedDownFully {
                self.filters.remove(index);
                pushdown_results.remove(index);
            } else {
                index += 1;
            }
        }
        if let LogicalKind::Get(get) = &mut op.kind {
            self.pushdown_barrier_filters(get, &mut barrier_filters);
        }
        self.filters.append(&mut barrier_filters);
        self.finish_pushdown(op)
    }

    /// Pushes the filters with a barrier into a scan of a table once every other filter is
    /// in it (DuckDB 2.0.1's `PushdownBarrierFilters`): the scan evaluates them last
    /// ([`roastedduck_storage::TableFilter::cost`]) and keeps that order. Only scans of
    /// tables, whose filter order roastedDuck controls, and filters on one column (a filter
    /// on several is only pushed partially and also prunes by statistics).
    fn pushdown_barrier_filters(&self, get: &mut LogicalGet, barrier_filters: &mut Vec<Filter>) {
        if barrier_filters.is_empty() || !self.filters.is_empty() || !get.is_native_table() {
            return;
        }
        barrier_filters.retain(|filter| {
            let expression = &filter.filter;
            if expression.is_volatile() {
                return true;
            }
            let bindings = crate::expression_util::column_bindings(expression);
            let Some(first) = bindings.first() else {
                return true;
            };
            if bindings.iter().any(|binding| binding != first) {
                return true;
            }
            try_pushdown_generic_expression(get, expression) != FilterPushdownResult::PushedDownFully
        });
    }
}

/// Adapt a removed predicate only when every leaf has a physical source
/// position. Never replay a partial condition after reading a file glob.
fn retain_file_bindings(expression: &mut roastedduck_planner::Expression, get: &LogicalGet) -> bool {
    if let roastedduck_planner::ExpressionKind::ColumnRef(column) = &mut expression.kind {
        let binding = column.binding;
        if column.depth != 0 || binding.table_index != get.table_index {
            return false;
        }
        let Some(id) = get.column_ids.get(binding.column_index as usize) else { return false };
        if id.index >= get.returned_types.len() as u64 || id.is_pushdown_extract() || id.has_type() {
            return false;
        }
        column.binding = roastedduck_planner::ColumnBinding::new(
            roastedduck_planner::operator::FileFilterInfo::TABLE_INDEX,
            id.index,
        );
        return true;
    }
    let mut valid = true;
    expression.for_each_child_mut(|child| valid &= retain_file_bindings(child, get));
    valid
}
