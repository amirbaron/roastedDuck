//! The match-domain rewrite of FULL OUTER joins whose condition holds a subquery that
//! references both sides (DuckDB 2.0.1's
//! `planner/subquery/pair_dependent_full_outer_join.cpp`).
//!
//! It uses the `D_R x D_S` construction of "Unnesting Arbitrary Subqueries": each side is
//! projected to the bindings the predicate references and deduplicated, the predicate is
//! evaluated once per pair of the domains' product, and the matching pairs join both sides
//! back. Volatile predicates add row identity, so that every physical pair is its own
//! domain pair.

use std::collections::HashSet;

use roastedduck_ast::{CteMaterialize, JoinRefType, JoinType};
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_types::{LogicalType, Value};

use super::create_identity_projection;
use super::row_number;
use crate::ColumnBinding;
use crate::ExpressionType;
use crate::binder::Binder;
use crate::binder::query_node::RecursiveDependentJoinPlanner;
use crate::binding_rewrite::{BindingReplacementGraph, ColumnBindingReplacer};
use crate::expression::{Expression, ExpressionKind};
use crate::operator::{JoinCondition, LogicalAggregate, LogicalKind, LogicalOperator};

/// DuckDB's `GenerateInternalColumnNames`.
fn generate_internal_column_names(count: usize, prefix: &str) -> Vec<ByteString> {
    (0..count)
        .map(|i| ByteString::from(format!("{prefix}{i}")))
        .collect()
}

/// DuckDB's `PairDependentJoinSide`.
struct PairDependentJoinSide {
    cte_index: u64,
    bindings: Vec<ColumnBinding>,
    types: Vec<LogicalType>,
    names: Vec<ByteString>,
    domain_positions: Vec<usize>,
    payload_count: usize,
    source: Option<LogicalOperator>,
}

/// DuckDB's `PairDependentDomain`.
struct PairDependentDomain {
    plan: LogicalOperator,
    original_bindings: Vec<ColumnBinding>,
    bindings: Vec<ColumnBinding>,
    types: Vec<LogicalType>,
}

/// DuckDB's `PairDependentSideRef`.
struct PairDependentSideRef {
    plan: LogicalOperator,
    payload_bindings: Vec<ColumnBinding>,
    domain_bindings: Vec<ColumnBinding>,
}

/// DuckDB's `AddCurrentJoinBinding`.
fn add_current_join_binding(
    binding: ColumnBinding,
    left_tables: &HashSet<u64>,
    right_tables: &HashSet<u64>,
    left_references: &mut HashSet<ColumnBinding>,
    right_references: &mut HashSet<ColumnBinding>,
) {
    if left_tables.contains(&binding.table_index) {
        left_references.insert(binding);
    } else if right_tables.contains(&binding.table_index) {
        right_references.insert(binding);
    }
}

/// DuckDB's `CollectPairDependentBindings`.
fn collect_pair_dependent_bindings(
    expression: &Expression,
    left_tables: &HashSet<u64>,
    right_tables: &HashSet<u64>,
    left_references: &mut HashSet<ColumnBinding>,
    right_references: &mut HashSet<ColumnBinding>,
) {
    if let ExpressionKind::ColumnRef(column) = &expression.kind {
        if column.depth == 0 {
            add_current_join_binding(
                column.binding,
                left_tables,
                right_tables,
                left_references,
                right_references,
            );
        }
        return;
    }
    if let ExpressionKind::Subquery(subquery) = &expression.kind {
        for column in &subquery.binder.correlated_columns {
            if column.depth == 1 {
                add_current_join_binding(
                    column.binding,
                    left_tables,
                    right_tables,
                    left_references,
                    right_references,
                );
            }
        }
    }
    roastedduck_common::stack::grow(|| {
        for child in expression.children() {
            collect_pair_dependent_bindings(
                child,
                left_tables,
                right_tables,
                left_references,
                right_references,
            );
        }
    });
}

/// DuckDB's `AddRowIdentity`.
fn add_row_identity(binder: &Binder, source: LogicalOperator) -> LogicalOperator {
    LogicalOperator::new(LogicalKind::Window {
        window_index: binder.generate_table_index(),
    })
    .with_expressions(vec![row_number(Vec::new(), Vec::new(), "__duckdb_pair_rowid")])
    .with_children(vec![source])
}

/// DuckDB's `PreparePairDependentJoinSide`.
fn prepare_pair_dependent_join_side(
    binder: &Binder,
    mut source: LogicalOperator,
    domain_bindings: &HashSet<ColumnBinding>,
    name_prefix: &str,
    preserve_row_identity: bool,
) -> Result<PairDependentJoinSide> {
    source.resolve_operator_types()?;
    let payload_count = source.column_bindings().len();
    if preserve_row_identity {
        source = add_row_identity(binder, source);
        source.resolve_operator_types()?;
    }
    let bindings = source.column_bindings();
    let types = source.types.clone();
    let names = generate_internal_column_names(types.len(), name_prefix);
    let mut domain_positions: Vec<usize> = (0..payload_count)
        .filter(|&i| domain_bindings.contains(&bindings[i]))
        .collect();
    if domain_positions.is_empty() {
        return Err(Error::internal(
            "Pair-dependent FULL OUTER join side has no domain bindings",
        ));
    }
    if preserve_row_identity {
        domain_positions.push(bindings.len() - 1);
    }
    Ok(PairDependentJoinSide {
        cte_index: binder.generate_table_index(),
        bindings,
        types,
        names,
        domain_positions,
        payload_count,
        source: Some(source),
    })
}

fn cte_ref(binder: &Binder, side: &PairDependentJoinSide) -> LogicalOperator {
    LogicalOperator::new(LogicalKind::CteRef {
        table_index: binder.generate_table_index(),
        cte_index: side.cte_index,
        chunk_types: side.types.clone(),
        bound_columns: side.names.clone(),
        correlated_columns: 0,
        is_recurring: false,
    })
}

/// DuckDB's `CreatePairDependentDomain`: the side's distinct domain values.
fn create_pair_dependent_domain(binder: &Binder, side: &PairDependentJoinSide) -> PairDependentDomain {
    let reference = cte_ref(binder, side);
    let cte_bindings = reference.column_bindings();
    let mut original_bindings = Vec::new();
    let mut types = Vec::new();
    let mut groups = Vec::new();
    for &position in &side.domain_positions {
        original_bindings.push(side.bindings[position]);
        types.push(side.types[position].clone());
        groups.push(Expression::column_ref(
            "",
            side.types[position].clone(),
            cte_bindings[position],
            0,
        ));
    }
    let plan = LogicalOperator::new(LogicalKind::Aggregate(Box::new(LogicalAggregate {
        group_index: binder.generate_table_index(),
        aggregate_index: binder.generate_table_index(),
        groupings_index: u64::MAX,
        groups,
        ..LogicalAggregate::default()
    })))
    .with_children(vec![reference]);
    let bindings = plan.column_bindings();
    PairDependentDomain {
        plan,
        original_bindings,
        bindings,
        types,
    }
}

/// DuckDB's `CreatePairDependentSideRef`.
fn create_pair_dependent_side_ref(binder: &Binder, side: &PairDependentJoinSide) -> PairDependentSideRef {
    let plan = cte_ref(binder, side);
    let bindings = plan.column_bindings();
    PairDependentSideRef {
        payload_bindings: bindings[..side.payload_count].to_vec(),
        domain_bindings: side
            .domain_positions
            .iter()
            .map(|&position| bindings[position])
            .collect(),
        plan,
    }
}

/// DuckDB's `AddNotDistinctConditions`.
fn add_not_distinct_conditions(
    conditions: &mut Vec<JoinCondition>,
    types: &[LogicalType],
    left_bindings: &[ColumnBinding],
    right_bindings: &[ColumnBinding],
) {
    for ((ty, left), right) in types.iter().zip(left_bindings).zip(right_bindings) {
        conditions.push(JoinCondition {
            left: Expression::column_ref("", ty.clone(), *left, 0),
            right: Expression::column_ref("", ty.clone(), *right, 0),
            comparison: ExpressionType::CompareNotDistinctFrom,
        });
    }
}

/// DuckDB's `AddMarkerCondition`: `marker IS NOT DISTINCT FROM true`, a non-comparison
/// condition (an arbitrary predicate here).
fn marker_condition(marker_binding: ColumnBinding) -> Expression {
    Expression::comparison(
        ExpressionType::CompareNotDistinctFrom,
        Expression::column_ref("", LogicalType::BOOLEAN, marker_binding, 0),
        Expression::constant(Value::boolean(true)),
    )
}

fn materialized_cte(
    name: ByteString,
    side: &mut PairDependentJoinSide,
    query: LogicalOperator,
) -> Result<LogicalOperator> {
    let source = side
        .source
        .take()
        .ok_or_else(|| Error::internal("pair-dependent join side used twice"))?;
    Ok(LogicalOperator::new(LogicalKind::MaterializedCte {
        ctename: name,
        table_index: side.cte_index,
        column_count: side.types.len() as u64,
        materialize: CteMaterialize::CteMaterializeDefault,
        correlated_columns: crate::binder::CorrelatedColumns::default(),
        filter_dependency: None,
    })
    .with_children(vec![source, query]))
}

/// DuckDB's `PairDependentFullOuterJoinPlanner::Plan`: the plan and the replacements of
/// the join's output bindings.
pub(crate) fn plan_pair_dependent_full_outer_join(
    binder: &mut Binder,
    mut condition: Expression,
    left: LogicalOperator,
    right: LogicalOperator,
    left_tables: &HashSet<u64>,
    right_tables: &HashSet<u64>,
) -> Result<(LogicalOperator, BindingReplacementGraph)> {
    let mut left_references = HashSet::new();
    let mut right_references = HashSet::new();
    collect_pair_dependent_bindings(
        &condition,
        left_tables,
        right_tables,
        &mut left_references,
        &mut right_references,
    );
    let preserve_row_identity = condition.is_volatile();
    let mut left_side = prepare_pair_dependent_join_side(
        binder,
        left,
        &left_references,
        "__duckdb_full_l_",
        preserve_row_identity,
    )?;
    let mut right_side = prepare_pair_dependent_join_side(
        binder,
        right,
        &right_references,
        "__duckdb_full_r_",
        preserve_row_identity,
    )?;
    let left_domain = create_pair_dependent_domain(binder, &left_side);
    let right_domain = create_pair_dependent_domain(binder, &right_side);

    let mut condition_replacer = ColumnBindingReplacer::correlated();
    condition_replacer.add_replacements(&left_domain.original_bindings, &left_domain.bindings)?;
    condition_replacer.add_replacements(&right_domain.original_bindings, &right_domain.bindings)?;
    condition_replacer.visit_expression(&mut condition, Some(binder));

    let match_root = LogicalOperator::cross_product(left_domain.plan, right_domain.plan);
    let mut match_projection = create_identity_projection(binder.generate_table_index(), match_root)?;
    match_projection.expressions.push(condition);
    RecursiveDependentJoinPlanner::plan(binder, &mut match_projection)?;
    match_projection.resolve_operator_types()?;
    let match_bindings = match_projection.column_bindings();
    let left_domain_count = left_domain.bindings.len();
    let left_match_bindings = match_bindings[..left_domain_count].to_vec();
    let right_match_bindings = match_bindings[left_domain_count..match_bindings.len() - 1].to_vec();
    let marker_binding = *match_bindings
        .last()
        .ok_or_else(|| Error::internal("pair-dependent match without a marker"))?;

    // S LEFT JOIN match emits every matching S row for each R domain and an unmatched S row
    // once.
    let right_ref = create_pair_dependent_side_ref(binder, &right_side);
    let mut right_match_conditions = Vec::new();
    add_not_distinct_conditions(
        &mut right_match_conditions,
        &right_domain.types,
        &right_ref.domain_bindings,
        &right_match_bindings,
    );
    let right_with_match = crate::create_join(
        JoinType::Left,
        JoinRefType::Regular,
        right_ref.plan,
        match_projection,
        right_match_conditions,
        vec![marker_condition(marker_binding)],
    )?;

    // R FULL JOIN the matching domain restores the matching pairs and the unmatched R rows.
    let left_ref = create_pair_dependent_side_ref(binder, &left_side);
    let mut final_conditions = Vec::new();
    add_not_distinct_conditions(
        &mut final_conditions,
        &left_domain.types,
        &left_ref.domain_bindings,
        &left_match_bindings,
    );
    let final_join = crate::create_join(
        JoinType::Outer,
        JoinRefType::Regular,
        left_ref.plan,
        right_with_match,
        final_conditions,
        vec![marker_condition(marker_binding)],
    )?;

    let mut output_expressions = Vec::new();
    for (i, binding) in left_ref.payload_bindings.iter().enumerate() {
        output_expressions.push(Expression::column_ref(
            "",
            left_side.types[i].clone(),
            *binding,
            0,
        ));
    }
    for (i, binding) in right_ref.payload_bindings.iter().enumerate() {
        output_expressions.push(Expression::column_ref(
            "",
            right_side.types[i].clone(),
            *binding,
            0,
        ));
    }
    let output = LogicalOperator::projection(binder.generate_table_index(), output_expressions, final_join);
    let output_bindings = output.column_bindings();
    let mut replacements = BindingReplacementGraph::default();
    for (binding, output) in left_side
        .bindings
        .iter()
        .zip(&output_bindings)
        .take(left_side.payload_count)
    {
        replacements.add(*binding, *output)?;
    }
    for i in 0..right_side.payload_count {
        replacements.add(
            right_side.bindings[i],
            output_bindings[left_side.payload_count + i],
        )?;
    }
    let right_name = ByteString::from(format!("__duckdb_pair_right_{}", right_side.cte_index));
    let plan = materialized_cte(right_name, &mut right_side, output)?;
    let left_name = ByteString::from(format!("__duckdb_pair_left_{}", left_side.cte_index));
    let plan = materialized_cte(left_name, &mut left_side, plan)?;
    Ok((plan, replacements))
}
