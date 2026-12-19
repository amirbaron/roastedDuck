//! Recursive CTEs (DuckDB's `bind_recursive_cte_node.cpp`): the anchor (left) is bound
//! first; the recursive part (right) sees the CTE, and `recurring.<name>`, as CTE
//! bindings producing the anchor's columns.

use crate::ColumnBinding;
use crate::expression::{AggregateType, Expression, ExpressionKind};
use crate::function_binder::FunctionBinder;
use roastedduck_ast::{ParsedExpression, ParsedExpressionKind, QueryNode, QueryNodeKind};
use roastedduck_catalog::{CatalogType, EntryKind};
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_types::LogicalType;

use super::bind_node;
use super::bind_setop_node::cast_operator_to_types;
use crate::LogicalOperatorType;
use crate::binder::{BindScope, Binder, Binding, BindingAlias, BindingKind, BoundStatement};
use crate::expression_binder::{BaseBinder, ExpressionBinder};
use crate::operator::{LogicalAggregate, LogicalKind, LogicalOperator};

/// A CTE binding of the recursive CTE for its right side.
fn recursive_binding(
    alias: BindingAlias,
    index: u64,
    names: &[roastedduck_common::ByteString],
    types: &[roastedduck_types::LogicalType],
) -> Result<Binding> {
    Binding::new(
        BindingKind::Cte {
            can_be_referenced: true,
            reference_count: 0,
            bind_state: None,
        },
        alias,
        types.to_vec(),
        names.to_vec(),
        index,
    )
}

/// Validate the expression before binding, including subqueries which
/// would themselves fail to bind against the aggregate's input.
struct SubqueryCheck(bool);

impl roastedduck_ast::visit::VisitorMut for SubqueryCheck {
    fn visit_expression(&mut self, expression: &mut ParsedExpression) {
        if matches!(expression.kind, ParsedExpressionKind::Subquery(_)) {
            self.0 = true;
        } else if !self.0 {
            roastedduck_ast::visit::walk_expression(self, expression);
        }
    }
}

fn key_column(expr: &Expression) -> Option<usize> {
    match &expr.kind {
        ExpressionKind::ColumnRef(column) => Some(column.binding.column_index as usize),
        _ => None,
    }
}

/// The payload is stored in column order, excluding the key columns.
/// Bind every aggregate against the anchor before installing any of its
/// result types on the recursive or recurring relations.
fn bind_keys(
    scope: &BindScope<'_>,
    targets: &mut [ParsedExpression],
    table_index: u64,
    name: &ByteString,
    names: &[ByteString],
    types: &mut [LogicalType],
) -> Result<(Vec<Expression>, Vec<Expression>)> {
    use roastedduck_ast::visit::VisitorMut;
    if targets.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let context = scope.binder.context.clone();
    let mut input = Binder::new(context.clone())?;
    input
        .bind_context
        .add_generic_binding(table_index, name, names.to_vec(), types.to_vec())?;
    let mut binder = BaseBinder::new(&mut input, None);
    let functions = FunctionBinder::new(&context);
    let mut keys = Vec::new();
    let mut is_key = vec![false; types.len()];
    let mut payload = vec![None; types.len()];
    for target in targets {
        if matches!(target.kind, ParsedExpressionKind::ColumnRef(_)) {
            if !target.alias.is_empty() {
                return Err(Error::binder(
                    "In USING KEY, only direct calls to an aggregate function can have an alias.",
                ));
            }
            let bound = binder.bind(target, true)?;
            let column =
                key_column(&bound).ok_or_else(|| Error::binder("USING KEY requires a column reference"))?;
            if !std::mem::replace(&mut is_key[column], true) {
                keys.push(bound);
            }
            continue;
        }
        let invalid = Error::binder(roastedduck_common::byte_format!(
            "'{target}' can't be used in the USING KEY clause.\nIt has to be either a column name as a key or a direct call to an aggregate function."
        ));
        let ParsedExpressionKind::Function(call) = &mut target.kind else {
            return Err(invalid);
        };
        if call.filter.is_some() {
            return Err(Error::binder(
                "FILTER clause is not yet supported for aggregates in USING KEY",
            ));
        }
        if !call.order_bys.orders.is_empty() {
            return Err(Error::binder(
                "ORDER BY clause is not yet supported for aggregates in USING KEY",
            ));
        }
        if call.distinct {
            return Err(Error::binder(
                "DISTINCT is not yet supported for aggregates in USING KEY",
            ));
        }
        let qualified = &call.qualified_name;
        let mut catalog = qualified.catalog().clone();
        let mut schema = qualified.schema_key();
        if catalog.is_empty()
            && !schema.is_empty()
            && !schema.is_nested()
            && context.catalog(schema.leaf()).is_some()
        {
            catalog = std::mem::take(&mut schema).leaf();
        }
        let Some(entry) = context.get_entry(
            &catalog,
            &schema,
            CatalogType::AggregateFunction,
            call.function_name(),
            true,
        )?
        else {
            return Err(invalid);
        };
        let EntryKind::AggregateFunction(overloads) = &entry.entry.kind else {
            return Err(invalid);
        };
        let mut arguments = Vec::new();
        for child in call.children_mut() {
            let subquery_error =
                || Error::binder("Subqueries are not yet supported for aggregates in USING KEY");
            let mut check = SubqueryCheck(false);
            check.visit_expression(child);
            if check.0 {
                return Err(subquery_error());
            }
            let bound = binder.bind(child, true)?;
            if bound.has_subquery() {
                return Err(subquery_error());
            }
            arguments.push(bound);
        }
        let column = if target.alias.is_empty() {
            arguments.first().and_then(key_column).ok_or_else(|| {
                Error::binder("In USING KEY, an aggregate must either have a column reference or an alias.")
            })?
        } else {
            names
                .iter()
                .position(|name| name.eq_ignore_ascii_case(&target.alias))
                .ok_or_else(|| {
                    Error::binder(roastedduck_common::byte_format!(
                        "Could not find column with name {} to bind aggregate to.",
                        target.alias
                    ))
                })?
        };
        let overload =
            functions.bind_aggregate_overload(overloads, &FunctionBinder::argument_types(&arguments))??;
        let aggregate =
            functions.bind_aggregate_function(overload, arguments, None, AggregateType::NonDistinct, None)?;
        if payload[column].replace(aggregate).is_some() {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Column {} referenced multiple times in USING KEY clause.\nTry using an alias for one of the aggregates.",
                names[column]
            )));
        }
    }
    if keys.is_empty() {
        return Err(Error::binder(
            "USING KEY clause requires at least one key column.",
        ));
    }
    let mut aggregates = Vec::new();
    for (i, aggregate) in payload.into_iter().enumerate() {
        if is_key[i] {
            if aggregate.is_some() {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "Column {} cannot be used as both key and aggregate in USING KEY clause.\nTry using an alias for the aggregation.",
                    names[i]
                )));
            }
            continue;
        }
        let aggregate = if let Some(bound) = aggregate {
            bound
        } else {
            let input = Expression::column_ref(
                names[i].clone(),
                types[i].clone(),
                ColumnBinding::new(table_index, i as u64),
                0,
            );
            super::builtin_aggregate(&context, "last", vec![input])?
        };
        types[i] = aggregate.return_type.clone();
        aggregates.push(aggregate);
    }
    Ok((keys, aggregates))
}

/// When neither side references the CTE, a grouped UNION ALL computes
/// the same keyed result without iterating the independent right side.
fn group_union(
    binder: &mut Binder,
    input: LogicalOperator,
    keys: Vec<Expression>,
    mut aggregates: Vec<Expression>,
    types: &[LogicalType],
) -> Result<LogicalOperator> {
    use crate::collation_binding::{CollationType, push_collation_with};
    let group_index = binder.generate_table_index();
    let aggregate_index = binder.generate_table_index();
    let mut columns = vec![None; types.len()];
    let mut groups = Vec::new();
    for key in keys {
        let index = key_column(&key).ok_or_else(|| Error::internal("Expected USING KEY column"))?;
        let (group, pushed) = push_collation_with(
            &binder.context,
            key.clone(),
            &types[index],
            CollationType::AllCollations,
        )?;
        columns[index] = Some(if pushed {
            let binding = ColumnBinding::new(aggregate_index, aggregates.len() as u64);
            aggregates.push(super::builtin_aggregate(&binder.context, "first", vec![key])?);
            binding
        } else {
            ColumnBinding::new(group_index, groups.len() as u64)
        });
        groups.push(group);
    }
    let mut payload = 0;
    let projections = columns
        .into_iter()
        .zip(types)
        .map(|(key, ty)| {
            let binding = key.unwrap_or_else(|| {
                let index = payload;
                payload += 1;
                ColumnBinding::new(aggregate_index, index)
            });
            Expression::column_ref("", ty.clone(), binding, 0)
        })
        .collect();
    let aggregate = LogicalOperator::new(LogicalKind::Aggregate(Box::new(LogicalAggregate {
        group_index,
        aggregate_index,
        groupings_index: u64::MAX,
        groups,
        grouping_sets: Vec::new(),
        grouping_functions: Vec::new(),
        group_stats: Vec::new(),
        distinct_validity: crate::TupleDataValidityType::default(),
    })))
    .with_expressions(aggregates)
    .with_children(vec![input]);
    Ok(LogicalOperator::projection(
        binder.generate_table_index(),
        projections,
        aggregate,
    ))
}

/// `left UNION [ALL] right` of `WITH RECURSIVE` (DuckDB's `Binder::BindNode(RecursiveCTENode &)`).
pub fn bind_recursive_cte(scope: &mut BindScope<'_>, node: &mut QueryNode) -> Result<BoundStatement> {
    if !node.modifiers.is_empty() {
        return Err(Error::not_implemented("FIXME: bind modifiers in recursive CTE"));
    }
    let QueryNodeKind::RecursiveCte(statement) = &mut node.kind else {
        return Err(Error::internal("expected a recursive CTE"));
    };
    let ctename = statement.cte_name.clone();
    let union_all = statement.union_all;
    let setop_index = scope.binder.generate_table_index();

    let mut left_binder = scope.binder.child()?;
    let left = {
        let mut left_scope = BindScope {
            binder: &mut left_binder,
            outer: Some(&mut *scope),
        };
        bind_node(&mut left_scope, &mut statement.left)?
    };
    // The CTE's columns are the anchor's, renamed by the aliases.
    let mut types = left.types.clone();
    let mut names = left.names.clone();
    for (name, alias) in names.iter_mut().zip(&statement.aliases) {
        if alias.is_empty() {
            return Err(Error::binder("column alias cannot be empty"));
        }
        name.clone_from(alias);
    }
    scope
        .binder
        .bind_context
        .add_generic_binding(setop_index, &ctename, names.clone(), types.clone())?;

    let (key_targets, payload_aggregates) = bind_keys(
        scope,
        &mut statement.key_targets,
        setop_index,
        &ctename,
        &names,
        &mut types,
    )?;
    let mut right_binder = scope.binder.child()?;
    let cte_alias = BindingAlias::new(&ctename);
    let recurring_alias = BindingAlias::qualified("", roastedduck_ast::SchemaKey::new("recurring"), &ctename);
    right_binder.bind_context.add_cte_binding(recursive_binding(
        cte_alias.clone(),
        setop_index,
        &names,
        if union_all { &left.types } else { &types },
    )?)?;
    right_binder.bind_context.add_cte_binding(recursive_binding(
        recurring_alias.clone(),
        setop_index,
        &names,
        &types,
    )?)?;
    let right = {
        let mut right_scope = BindScope {
            binder: &mut right_binder,
            outer: Some(&mut *scope),
        };
        bind_node(&mut right_scope, &mut statement.right)?
    };
    for column in &left_binder.correlated_columns.clone() {
        right_binder.add_correlated_column(column.clone());
    }
    scope.binder.move_correlated_expressions(&mut left_binder);
    scope.binder.move_correlated_expressions(&mut right_binder);

    if left.types.len() != right.types.len() {
        return Err(Error::binder(
            "Set operations can only apply to expressions with the same number of result columns",
        ));
    }
    left_binder.is_outside_flattened = scope.binder.is_outside_flattened;
    right_binder.is_outside_flattened = scope.binder.is_outside_flattened;
    scope.binder.has_unplanned_dependent_joins = scope.binder.has_unplanned_dependent_joins
        || left_binder.has_unplanned_dependent_joins
        || right_binder.has_unplanned_dependent_joins;
    let left_node = cast_operator_to_types(scope.binder, &left.types, &left.types, left.plan)?;
    let right_node = cast_operator_to_types(scope.binder, &right.types, &left.types, right.plan)?;

    let referenced = |alias: &BindingAlias| {
        right_binder
            .bind_context
            .cte_binding(alias)
            .is_some_and(crate::binder::Binding::is_referenced)
    };
    let ref_recurring = referenced(&recurring_alias);
    let ref_cte = referenced(&cte_alias);
    let plan = if !ref_cte && !ref_recurring {
        let root = LogicalOperator::new(LogicalKind::SetOperation {
            operator_type: LogicalOperatorType::LogicalUnion,
            table_index: setop_index,
            column_count: types.len() as u64,
            setop_all: union_all || !key_targets.is_empty(),
            allow_out_of_order: true,
        })
        .with_children(vec![left_node, right_node]);
        if key_targets.is_empty() {
            root
        } else {
            group_union(scope.binder, root, key_targets, payload_aggregates, &types)?
        }
    } else {
        LogicalOperator::new(LogicalKind::RecursiveCte {
            ctename,
            table_index: setop_index,
            column_count: types.len() as u64,
            union_all,
            key_targets,
            payload_aggregates,
            default_collation: scope.binder.context.config.default_collation.clone(),
            correlated_columns: crate::binder::CorrelatedColumns::default(),
            ref_recurring,
        })
        .with_children(vec![left_node, right_node])
    };
    Ok(BoundStatement::new(plan, names, types))
}
