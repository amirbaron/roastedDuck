//! A PIVOT spreads the per-group aggregate lists using the companion list
//! of keys. Missing targets use the corresponding aggregate on empty input.

use roastedduck_ast::{
    BaseTableRef, CaseCheck, CaseExpression, CommonTableExpressionInfo, CteMaterialize, ExpressionType,
    FunctionArgument, JoinRef, JoinRefType, JoinType, LambdaExpression, LambdaSyntaxType, OrderType,
    ParsedExpression, ParsedExpressionKind, QualifiedName, TableRefKind,
};
use roastedduck_common::ByteString;
use roastedduck_types::{LogicalTypeId, Value};
use std::collections::HashSet;

use super::expression::system_name;
use super::{
    BindingContext, ExportContext, ExportRelation, ExportResult, ExpressionExporter, child_column, column,
    create_subquery, empty_select, field_identifier, select_query, system_function, table_ref,
    unsupported_feature,
};
use crate::operator::BoundPivotInfo;
use crate::{Expression, ExpressionKind, LogicalOperator};

fn default_aggregate(
    exporter: &mut ExpressionExporter<'_>,
    expr: &Expression,
) -> ExportResult<ParsedExpression> {
    fn replace_columns(expr: &mut Expression) -> bool {
        if let ExpressionKind::ColumnRef(column) = &expr.kind {
            if column.depth != 0 {
                return false;
            }
            *expr = Expression::constant(Value::null(expr.return_type.clone()));
            return true;
        }
        let mut valid = true;
        expr.for_each_child_mut(|child| valid &= replace_columns(child));
        valid
    }
    let mut copy = expr.clone();
    if !replace_columns(&mut copy) {
        return Err(unsupported_feature(
            "The PIVOT default contains an unresolved outer reference",
        ));
    }
    let ExpressionKind::Aggregate(aggregate) = &copy.kind else {
        return Err(unsupported_feature("Expected an aggregate for a PIVOT default"));
    };
    if aggregate.function.errors == roastedduck_function::FunctionErrors::CanThrowRuntimeError {
        return Err(unsupported_feature(
            "A volatile or fallible PIVOT default must be evaluated before query execution",
        ));
    }
    if copy.return_type.is_aggregate_state() {
        return Err(unsupported_feature(
            "The PIVOT default requires an ordinary aggregate invocation",
        ));
    }
    let call = exporter.export_aggregate_call(&copy, aggregate)?;
    Ok(ParsedExpression::new(
        ExpressionType::Function,
        ParsedExpressionKind::Function(Box::new(call)),
    ))
}

impl ExportContext<'_> {
    pub(super) fn export_pivot(
        &mut self,
        op: &LogicalOperator,
        info: &BoundPivotInfo,
    ) -> ExportResult<ExportRelation> {
        let fields = Self::create_fields(op)?;
        let groups = info.group_count as usize;
        let n = info.aggregates.len();
        let invalid = || unsupported_feature("The PIVOT output does not match the aggregate lists");
        let [input] = op.children.as_slice() else {
            return Err(invalid());
        };
        if n == 0
            || info.pivot_values.is_empty()
            || !info.pivot_values.len().is_multiple_of(n)
            || groups.checked_add(info.pivot_values.len()) != Some(fields.len())
            || input.types.len() != groups + n + 1
            || info.types != op.types
        {
            return Err(invalid());
        }
        for (i, ty) in input.types.iter().take(groups).enumerate() {
            if !ty.equals_including_collation(&info.types[i]) {
                return Err(invalid());
            }
        }
        if input.types[groups + n].id() != LogicalTypeId::List
            || input.types[groups + n]
                .child_type()
                .is_none_or(|ty| ty.id() != LogicalTypeId::Varchar)
        {
            return Err(invalid());
        }
        let mut defaults = empty_select();
        defaults.where_clause = Some(Box::new(ParsedExpression::boolean_constant(false)));
        let name = self.next_alias(b"");
        let context = BindingContext::default();
        let mut exporter = ExpressionExporter::new(&context).with_client(self.client);
        for (i, aggregate) in info.aggregates.iter().enumerate() {
            let list = &input.types[groups + i];
            if list.id() != LogicalTypeId::List
                || list
                    .child_type()
                    .is_none_or(|ty| !ty.equals_including_collation(&aggregate.return_type))
            {
                return Err(invalid());
            }
            defaults
                .select_list
                .push(default_aggregate(&mut exporter, aggregate)?.with_alias(field_identifier(i)));
        }
        let child = self.export_child(input)?;
        let key = self.next_alias(b"");
        let keys = child_column(&child, groups + n, false);
        let key_ref = column(vec![key]);
        let lambda = ParsedExpression::new(
            ExpressionType::Lambda,
            ParsedExpressionKind::Lambda(LambdaExpression {
                lhs: Box::new(key_ref.clone()),
                expr: Box::new(system_function("encode", vec![key_ref])),
                syntax_type: LambdaSyntaxType::LambdaKeyword,
            }),
        );
        let bytes = system_function("list_transform", vec![keys.clone(), lambda]);
        // Search from the end to match the last write to a pivot cell.
        let reversed = system_function("list_reverse", vec![bytes]);
        let length = system_function("len", vec![keys]);
        let mut args = Vec::with_capacity(fields.len());
        let mut append = |expr| args.push(FunctionArgument::named(field_identifier(args.len()), expr));
        for i in 0..groups {
            append(child_column(&child, i, false));
        }
        let mut seen = HashSet::new();
        for (target, keys) in info.pivot_values.chunks_exact(n).enumerate() {
            if keys.iter().any(|key| key != &keys[0]) {
                return Err(invalid());
            }
            let first = seen.insert(&keys[0]);
            let encoded = system_function("encode", vec![ParsedExpression::string_constant(keys[0].clone())]);
            let position = system_function("list_position", vec![reversed.clone(), encoded]);
            let index = system_function(
                "-",
                vec![
                    system_function(
                        "+",
                        vec![length.clone(), ParsedExpression::constant(Value::bigint(1))],
                    ),
                    position.clone(),
                ],
            );
            for (i, aggregate) in info.aggregates.iter().enumerate() {
                if !info.types[groups + target * n + i].equals_including_collation(&aggregate.return_type) {
                    return Err(invalid());
                }
                let fallback = column(vec![name.clone(), field_identifier(i)]);
                if !first {
                    append(fallback);
                    continue;
                }
                let value = system_function(
                    "list_extract",
                    vec![child_column(&child, groups + i, false), index.clone()],
                );
                let missing =
                    ParsedExpression::operator(ExpressionType::OperatorIsNull, vec![position.clone()]);
                append(ParsedExpression::new(
                    ExpressionType::CaseExpr,
                    ParsedExpressionKind::Case(CaseExpression::new(
                        vec![CaseCheck {
                            when_expr: Box::new(missing),
                            then_expr: Box::new(fallback),
                        }],
                        value,
                    )),
                ));
            }
        }
        let reference = table_ref(
            TableRefKind::BaseTable(Box::new(BaseTableRef {
                qualified_name: QualifiedName::new(name.clone()),
                column_name_alias: Vec::new(),
                at_clause: None,
            })),
            name.clone(),
        );
        let mut select = empty_select();
        select.from_table = Box::new(table_ref(
            TableRefKind::Join(Box::new(JoinRef {
                left: Box::new(create_subquery(child)),
                right: Box::new(reference),
                join_type: JoinType::Inner,
                ref_type: JoinRefType::Cross,
                condition: None,
                using_columns: Vec::new(),
                delim_flipped: false,
                duplicate_eliminated_columns: Vec::new(),
                is_implicit: false,
                ranking_expression: None,
                nearest_count: 0,
                nearest_order_type: OrderType::Ascending,
                nearest_approx: false,
            })),
            ByteString::new(),
        ));
        let packed = ParsedExpression::function_with_arguments(system_name(b"struct_pack"), args);
        let mut result = self.export_row(select, packed, fields);
        result.query.cte_map.map.insert(
            name,
            CommonTableExpressionInfo {
                aliases: Vec::new(),
                query_node: Box::new(select_query(defaults)),
                materialized: CteMaterialize::CteMaterializeAlways,
                key_targets: Vec::new(),
                payload_aggregates: Vec::new(),
                is_trigger_generated: false,
            },
        );
        Ok(result)
    }
}
