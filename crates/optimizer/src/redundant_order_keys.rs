//! Track complete uniqueness guarantees through operators that preserve
//! them. Once a sort prefix is unique, no later key can break a tie.

use std::collections::{BTreeMap, BTreeSet};

use roastedduck_ast::Constraint;
use roastedduck_catalog::EntryKind;
use roastedduck_planner::operator::LogicalGet;
use roastedduck_planner::{ColumnBinding, LogicalKind, LogicalOperator};

type Key = BTreeSet<ColumnBinding>;

fn table_keys(get: &LogicalGet) -> Vec<Key> {
    if !get.is_native_table() || !get.projected_input.is_empty() {
        return Vec::new();
    }
    let Some(EntryKind::Table(table)) = get.table.as_ref().map(|table| &table.kind) else {
        return Vec::new();
    };
    let mut bindings = BTreeMap::new();
    for (position, column) in get.column_ids.iter().enumerate() {
        if !column.has_primary_index()
            || column.has_children()
            || column.is_pushdown_extract()
            || (!get.projection_ids.is_empty() && !get.projection_ids.contains(&(position as u64)))
        {
            continue;
        }
        let Some(name) = get.names.get(column.index as usize) else {
            continue;
        };
        let Some((logical, _)) = table.column(name) else {
            continue;
        };
        bindings
            .entry(logical as u64)
            .or_insert(ColumnBinding::new(get.table_index, position as u64));
    }
    let non_null: BTreeSet<_> = table
        .constraints
        .iter()
        .filter_map(|constraint| match constraint {
            Constraint::NotNull(value) => Some(value.index.0),
            _ => None,
        })
        .collect();
    table
        .constraints
        .iter()
        .filter_map(|constraint| {
            let Constraint::Unique(unique) = constraint else {
                return None;
            };
            let get_column = |index| {
                if !unique.is_primary_key && !non_null.contains(&index) {
                    return None;
                }
                bindings.get(&index).copied()
            };
            if unique.index.0 != u64::MAX {
                return Some(Key::from([get_column(unique.index.0)?]));
            }
            let key: Key = unique
                .columns
                .iter()
                .map(|name| get_column(table.column(name)?.0 as u64))
                .collect::<Option<_>>()?;
            (!key.is_empty()).then_some(key)
        })
        .collect()
}

pub(super) fn remove_redundant_keys(plan: &mut LogicalOperator) {
    visit(plan);
}

fn visit(node: &mut LogicalOperator) -> Vec<Key> {
    let keys = if let [child] = node.children.as_mut_slice() {
        visit(child)
    } else {
        // Still optimize sorts below a join, but a join can duplicate its inputs.
        for child in &mut node.children {
            visit(child);
        }
        Vec::new()
    };
    match &mut node.kind {
        LogicalKind::Get(get) => table_keys(get),
        LogicalKind::Filter { .. } | LogicalKind::Limit { .. } => keys,
        LogicalKind::Projection { table_index } if !keys.is_empty() => {
            let mut forwarded = BTreeMap::new();
            for (index, expr) in node.expressions.iter().enumerate() {
                if let Some(column) = expr.as_column_ref() {
                    forwarded
                        .entry(column.binding)
                        .or_insert(ColumnBinding::new(*table_index, index as u64));
                }
            }
            keys.iter()
                .filter_map(|key| {
                    key.iter()
                        .map(|binding| forwarded.get(binding).copied())
                        .collect::<Option<Key>>()
                })
                .collect()
        }
        LogicalKind::Aggregate(agg)
            if !agg.groups.is_empty()
                && agg.grouping_sets.len() <= 1
                && agg.grouping_functions.is_empty() =>
        {
            let key: Key = (0..agg.groups.len() as u64)
                .filter(|index| agg.grouping_sets.first().is_none_or(|set| set.contains(index)))
                .map(|index| ColumnBinding::new(agg.group_index, index))
                .collect();
            if agg
                .grouping_sets
                .first()
                .is_some_and(|set| set.len() != key.len())
                || key.is_empty()
            {
                return Vec::new();
            }
            vec![key]
        }
        LogicalKind::Distinct { distinct_targets, .. } if !distinct_targets.is_empty() => distinct_targets
            .iter()
            .map(|expr| expr.as_column_ref().map(|column| column.binding))
            .collect::<Option<Key>>()
            .into_iter()
            .collect(),
        LogicalKind::Order { orders, .. } => {
            let mut prefix = Key::new();
            for (index, order) in orders.iter().enumerate().take(orders.len().saturating_sub(1)) {
                if let Some(column) = order.expression.as_column_ref() {
                    prefix.insert(column.binding);
                    if keys.iter().any(|key| key.is_subset(&prefix)) {
                        orders.truncate(index + 1);
                        break;
                    }
                }
            }
            keys
        }
        _ => Vec::new(),
    }
}
