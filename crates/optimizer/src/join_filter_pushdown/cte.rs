//! Runtime filters on shared inputs (DuckDB's `cte_runtime_filter_pushdown.cpp`).
//! Each reader supplies a conjunction, and the producer may apply their
//! disjunction only when every reader is covered on the same scan column.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use roastedduck_ast::ExpressionType;
use roastedduck_common::Result;
use roastedduck_planner::operator::{JoinFilter, JoinFilterTarget};
use roastedduck_planner::{ColumnBinding, LogicalKind, LogicalOperator, LogicalOperatorType};
use roastedduck_storage::table_filter::DynamicTableFilterSet;
use roastedduck_types::{LogicalType, LogicalTypeId};

use super::{
    Expansion, FilterColumn, PushdownColumn, Search, find_filter_targets, is_filtering,
    join_type_allows_filters, operator_at_path, pushdown_expression,
};

pub(super) fn collect(plan: &mut LogicalOperator) -> Result<()> {
    if let LogicalKind::MaterializedCte { table_index, .. } = &plan.kind
        && let [definition, query] = plan.children.as_mut_slice()
    {
        collect(query)?;
        generate(*table_index, definition, query)?;
        return collect(definition);
    }
    for child in &mut plan.children {
        collect(child)?;
    }
    Ok(())
}

struct Contribution {
    join: Vec<usize>,
    condition: usize,
    reader: usize,
    storage_type: LogicalType,
}

// Keyed by the scan's path in the definition and position in its scan columns.
type Contributions = BTreeMap<(Vec<usize>, usize), Vec<Contribution>>;

fn generate(cte: u64, definition: &mut LogicalOperator, query: &mut LogicalOperator) -> Result<()> {
    let mut readers = HashMap::new();
    let mut joins = Vec::new();
    let mut pending = vec![(Vec::new(), &*query)];
    while let Some((path, node)) = pending.pop() {
        if let LogicalKind::CteRef {
            cte_index,
            table_index,
            is_recurring,
            correlated_columns,
            chunk_types,
            ..
        } = &node.kind
            && *cte_index == cte
        {
            if readers.is_empty() {
                definition.resolve_operator_types()?;
            }
            if *is_recurring
                || *correlated_columns != 0
                || chunk_types != &definition.types
                || readers.insert(*table_index, readers.len()).is_some()
            {
                return Ok(());
            }
        }
        if node.operator_type() == LogicalOperatorType::LogicalComparisonJoin {
            joins.push((path.clone(), node));
        }
        for (i, child) in node.children.iter().enumerate().rev() {
            let mut next = path.clone();
            next.push(i);
            pending.push((next, child));
        }
    }
    if readers.len() < 2 || joins.is_empty() {
        return Ok(());
    }
    let bindings = definition.column_bindings();
    let mut contributions = Contributions::new();
    for (path, node) in joins {
        contribute(&path, node, &readers, definition, &bindings, &mut contributions);
    }
    for ((path, column), parts) in contributions {
        let mut covered = vec![false; readers.len()];
        for part in &parts {
            covered[part.reader] = true;
        }
        if !covered.iter().all(|&value| value) {
            continue;
        }
        let Some(scan) = operator_at_path(definition, &path) else {
            continue;
        };
        let LogicalKind::Get(get) = &mut scan.kind else {
            continue;
        };
        let filters = get
            .dynamic_filters
            .get_or_insert_with(|| Arc::new(DynamicTableFilterSet::default()));
        let alternatives = filters.add_disjunction(column, readers.len());
        for part in parts {
            let Some(operator) = operator_at_path(query, &part.join) else {
                continue;
            };
            let LogicalKind::ComparisonJoin(join) = &mut operator.kind else {
                continue;
            };
            let target = JoinFilterTarget {
                casts: Some(Vec::new()),
                null_safe: false,
                dynamic_filters: Arc::clone(&alternatives[part.reader]),
                column_index: column,
                storage_type: part.storage_type,
                estimated_scan_cardinality: scan.estimated_cardinality.unwrap_or(0),
            };
            if let Some(filter) = join
                .join_filters
                .iter_mut()
                .find(|f| f.condition == part.condition)
            {
                filter.targets.push(target);
            } else {
                join.join_filters.push(JoinFilter {
                    condition: part.condition,
                    targets: vec![target],
                    build_side_has_filter: operator.children.get(1).is_some_and(is_filtering),
                });
            }
        }
    }
    Ok(())
}

fn contribute(
    path: &[usize],
    node: &LogicalOperator,
    readers: &HashMap<u64, usize>,
    definition: &LogicalOperator,
    bindings: &[ColumnBinding],
    contributions: &mut Contributions,
) {
    let LogicalKind::ComparisonJoin(join) = &node.kind else {
        return;
    };
    if !join_type_allows_filters(join.join_type) || join.conditions.iter().any(|c| c.left.is_volatile()) {
        return;
    }
    let mut columns = Vec::new();
    for (index, condition) in join.conditions.iter().enumerate() {
        let mut key = PushdownColumn {
            binding: ColumnBinding::default(),
            storage_type: None,
        };
        if condition.comparison == ExpressionType::CompareEqual
            && pushdown_expression(&condition.left, &mut key, false)
        {
            columns.push(FilterColumn {
                join_filter: index,
                binding: key.binding,
                path: super::casts::CastPath::default(),
            });
        }
    }
    let mut targets = Vec::new();
    find_filter_targets(
        &node.children[0],
        columns,
        &mut Vec::new(),
        &mut targets,
        Search::Consumer,
        Expansion::Required,
    );
    for target in targets {
        for (mut key, _) in target.columns {
            let Some(&reader) = readers.get(&key.binding.table_index) else {
                continue;
            };
            let Some(&binding) = bindings.get(key.binding.column_index as usize) else {
                continue;
            };
            key.binding = binding;
            let mut scans = Vec::new();
            find_filter_targets(
                definition,
                vec![key],
                &mut Vec::new(),
                &mut scans,
                Search::Definition,
                Expansion::Required,
            );
            for scan in scans {
                for (column, storage_type) in scan.columns {
                    if storage_type.id() == LogicalTypeId::Variant {
                        continue;
                    }
                    contributions
                        .entry((scan.path.clone(), column.binding.column_index as usize))
                        .or_default()
                        .push(Contribution {
                            join: path.to_vec(),
                            condition: column.join_filter,
                            reader,
                            storage_type,
                        });
                }
            }
        }
    }
}
