//! Export a scalar LIMIT input as a materialized CTE. Both the child plan
//! and the modifier must read the same row, even for volatile producers.

use super::{
    BindingContext, ExportContext, ExportRelation, ExportResult, ExpressionExporter, VerificationIssue,
    column, create_subquery, empty_select, field_identifier, propagate_semantic_types, select_query,
    table_ref, unsupported_feature,
};
use crate::operator::BoundLimitNode;
use crate::{ColumnBinding, Expression, ExpressionKind, LogicalKind, LogicalOperator};
use roastedduck_ast::{
    BaseTableRef, CommonTableExpressionInfo, CteMaterialize, ExpressionType, LimitModifier, LimitValueType,
    ParsedExpression, ParsedExpressionKind, QualifiedName, ResultModifier, SelectStatement,
    SubqueryExpression, SubqueryType, TableRefKind,
};
use roastedduck_types::Value;

fn invalid_binding() -> Vec<VerificationIssue> {
    unsupported_feature("SQL LIMIT requires an independent, single-row scalar input")
}

/// Only operators that necessarily produce one row may supply a scalar.
fn single_row(op: &LogicalOperator, ctes: &mut Vec<u64>) -> bool {
    roastedduck_common::stack::grow(|| match &op.kind {
        LogicalKind::DummyScan { .. } => true,
        LogicalKind::Aggregate(agg) => agg.groups.is_empty() && agg.grouping_sets.len() <= 1,
        LogicalKind::Projection { .. } => single_row(&op.children[0], ctes),
        LogicalKind::ExpressionGet { expressions, .. } => {
            expressions.len() == 1 && single_row(&op.children[0], ctes)
        }
        LogicalKind::CrossProduct => op.children.iter().all(|child| single_row(child, ctes)),
        LogicalKind::MaterializedCte { table_index, .. } => {
            let depth = ctes.len();
            if single_row(&op.children[0], ctes) {
                ctes.push(*table_index);
            }
            let single = single_row(&op.children[1], ctes);
            ctes.truncate(depth);
            single
        }
        LogicalKind::CteRef { cte_index, .. } => ctes.contains(cte_index),
        _ => false,
    })
}

impl ExportContext<'_> {
    fn limit_column(
        &mut self,
        binding: ColumnBinding,
        input: &LogicalOperator,
    ) -> ExportResult<ParsedExpression> {
        let position = input
            .column_bindings()
            .iter()
            .position(|key| *key == binding)
            .ok_or_else(invalid_binding)?;
        match &input.kind {
            LogicalKind::Projection { .. } => {
                let expr = input.expressions.get(position).ok_or_else(invalid_binding)?;
                return self.limit_expression(expr, &input.children[0]);
            }
            LogicalKind::Order { .. } => return self.limit_column(binding, &input.children[0]),
            LogicalKind::CrossProduct => {}
            _ => return Err(invalid_binding()),
        }
        for child in &input.children {
            let Some(index) = child.column_bindings().iter().position(|key| *key == binding) else {
                continue;
            };
            if !single_row(child, &mut Vec::new()) {
                return self.limit_column(binding, child);
            }
            let id = child.node_id();
            let name = if let Some((_, source)) = self.limit_sources.iter().find(|(key, _)| *key == id) {
                source.alias.clone()
            } else {
                let source = self.export_child(child)?;
                let name = source.alias.clone();
                self.limit_sources.push((id, source));
                name
            };
            let mut select = empty_select();
            select.select_list.push(column(vec![field_identifier(index)]));
            select.from_table = Box::new(table_ref(
                TableRefKind::BaseTable(Box::new(BaseTableRef {
                    qualified_name: QualifiedName::new(name),
                    column_name_alias: Vec::new(),
                    at_clause: None,
                })),
                roastedduck_common::ByteString::new(),
            ));
            return Ok(ParsedExpression::new(
                ExpressionType::Subquery,
                ParsedExpressionKind::Subquery(SubqueryExpression {
                    subquery_type: SubqueryType::Scalar,
                    subquery: Box::new(SelectStatement {
                        node: Box::new(select_query(select)),
                        named_param_map: roastedduck_common::CaseInsensitiveMap::default(),
                    }),
                    child: None,
                    comparison_type: ExpressionType::Invalid,
                }),
            ));
        }
        Err(invalid_binding())
    }

    fn limit_expression(
        &mut self,
        expression: &Expression,
        input: &LogicalOperator,
    ) -> ExportResult<ParsedExpression> {
        if expression.is_volatile() {
            return Err(invalid_binding());
        }
        let mut context = BindingContext::default();
        let mut pending = vec![expression];
        while let Some(expr) = pending.pop() {
            if let ExpressionKind::ColumnRef(column) = &expr.kind {
                if column.depth != 0 {
                    return Err(invalid_binding());
                }
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    context.substitutions.entry(column.binding)
                {
                    let scalar =
                        roastedduck_common::stack::grow(|| self.limit_column(column.binding, input))?;
                    entry.insert(scalar);
                }
            } else {
                pending.extend(expr.children());
            }
        }
        ExpressionExporter::new(&context)
            .with_client(self.client)
            .export(expression)
    }

    /// `LogicalLimit::ToSQL` with constant and scalar limits.
    pub(super) fn export_limit(
        &mut self,
        op: &LogicalOperator,
        limit: &BoundLimitNode,
        offset: &BoundLimitNode,
    ) -> ExportResult<ExportRelation> {
        let first = self.limit_sources.len();
        let mut fields = Self::create_fields(op)?;
        let mut modifier = LimitModifier {
            limit: None,
            offset: None,
            limit_type: LimitValueType::RowCount,
        };
        for (value, is_limit) in [(limit, true), (offset, false)] {
            let target = match value {
                BoundLimitNode::Unset => None,
                BoundLimitNode::ConstantValue(constant) => {
                    Some(ParsedExpression::constant(Value::bigint(*constant as i64)))
                }
                BoundLimitNode::ConstantPercentage(percentage) => {
                    modifier.limit_type = LimitValueType::Percentage;
                    Some(ParsedExpression::constant(Value::double(*percentage)))
                }
                BoundLimitNode::ExpressionValue(expression)
                | BoundLimitNode::ExpressionPercentage(expression) => {
                    if matches!(value, BoundLimitNode::ExpressionPercentage(_)) {
                        modifier.limit_type = LimitValueType::Percentage;
                    }
                    Some(self.limit_expression(expression, &op.children[0])?)
                }
            };
            if is_limit {
                modifier.limit = target.map(Box::new);
            } else {
                modifier.offset = target.map(Box::new);
            }
        }
        let child = self.export_child(&op.children[0])?;
        propagate_semantic_types(&mut fields, &[&child]);
        // Keep the ordering and its LIMIT consumer in the same query scope.
        let has_limit = child
            .relation
            .query
            .modifiers
            .iter()
            .any(|existing| matches!(existing, ResultModifier::Limit(_)));
        let mut query = if has_limit {
            let mut select = Self::forward_fields(&child, &fields, false);
            select.from_table = Box::new(create_subquery(child));
            select_query(select)
        } else {
            child.relation.query
        };
        query.modifiers.push(ResultModifier::Limit(modifier));
        for (_, producer) in self.limit_sources.drain(first..) {
            let aliases = (0..producer.relation.fields.len())
                .map(field_identifier)
                .collect();
            query.cte_map.map.insert(
                producer.alias,
                CommonTableExpressionInfo {
                    aliases,
                    query_node: Box::new(producer.relation.query),
                    materialized: CteMaterialize::CteMaterializeAlways,
                    key_targets: Vec::new(),
                    payload_aggregates: Vec::new(),
                    is_trigger_generated: false,
                },
            );
        }
        Ok(ExportRelation { query, fields })
    }
}
