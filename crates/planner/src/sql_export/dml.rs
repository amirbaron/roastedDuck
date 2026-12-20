//! Reconstruct writes from the bound operators. The original SQL text may
//! predate default expansion, conflict rewriting or projection pruning.

use roastedduck_ast::{
    BaseTableRef, DeleteQueryNode, ExpressionType, InsertColumnOrder, InsertQueryNode, MergeActionCondition,
    MergeActionType, MergeIntoAction, MergeQueryNode, ParsedExpression, ParsedExpressionKind, QualifiedName,
    QueryNode, QueryNodeKind, SelectStatement, SubqueryExpression, SubqueryType, TableRef, TableRefKind,
    UpdateQueryNode, UpdateSetInfo,
};
use roastedduck_catalog::EntryKind;
use roastedduck_common::ByteString;
use roastedduck_types::LogicalType;

use super::{
    BindingContext, ExportContext, ExportRelation, ExportResult, ExpressionExporter, ResolvedColumn,
    binding_context, child_column, column, create_subquery, empty_select, field_identifier, plain_scope,
    select_query, set_child_scope, table_ref, unsupported_feature,
};
use crate::{ColumnBinding, Expression, ExpressionKind, LogicalKind, LogicalOperator};

/// SQL identifiers in physical column order. Generated columns never
/// appear in the target list, but their bound expressions may be returned.
struct Target {
    name: QualifiedName,
    columns: Vec<(ByteString, LogicalType)>,
    index: u64,
    returning: bool,
    virtual_column: Option<(&'static str, LogicalType)>,
}

impl Target {
    fn from_operator(op: &LogicalOperator) -> ExportResult<Self> {
        let (entry, catalog, schema, index, returning, virtual_column) = match &op.kind {
            LogicalKind::Insert(i) => (
                &i.table,
                &i.catalog,
                &i.schema,
                i.table_index,
                i.return_chunk,
                None,
            ),
            LogicalKind::Update(u) => {
                if u.capture_old_rows {
                    return Err(unsupported_feature(
                        "UPDATE with OLD row capture cannot be exported",
                    ));
                }
                (
                    &u.table,
                    &u.catalog,
                    &u.schema,
                    u.table_index,
                    u.return_chunk,
                    None,
                )
            }
            LogicalKind::Delete(d) => (
                &d.table,
                &d.catalog,
                &d.schema,
                d.table_index,
                d.return_chunk,
                Some(("rowid", LogicalType::BIGINT)),
            ),
            LogicalKind::MergeInto(m) => (
                &m.table,
                &m.catalog,
                &m.schema,
                m.table_index,
                m.return_chunk,
                Some(("merge_action", LogicalType::VARCHAR)),
            ),
            _ => return Err(unsupported_feature("Expected a data-modifying statement")),
        };
        let EntryKind::Table(table) = &entry.kind else {
            return Err(unsupported_feature(
                "Expected a base table as the modified relation",
            ));
        };
        if !matches!(op.kind, LogicalKind::Insert(_)) && table.column("rowid").is_some() {
            return Err(unsupported_feature(
                "The modified table does not expose an exportable row-id column",
            ));
        }
        let columns = table
            .physical_columns()
            .map(|(_, _, col)| (col.name.clone(), col.logical_type.clone()))
            .collect();
        Ok(Self {
            name: QualifiedName::from_parts(catalog.clone(), schema, entry.name().clone()),
            columns,
            index,
            returning,
            virtual_column,
        })
    }

    fn table(&self) -> TableRef {
        table_ref(
            TableRefKind::BaseTable(Box::new(BaseTableRef {
                qualified_name: self.name.clone(),
                at_clause: None,
                column_name_alias: Vec::new(),
            })),
            ByteString::new(),
        )
    }

    fn names(&self) -> Vec<ByteString> {
        self.columns.iter().map(|(name, _)| name.clone()).collect()
    }

    fn match_row(&self, source: ParsedExpression) -> ParsedExpression {
        ParsedExpression::comparison(
            ExpressionType::CompareEqual,
            column(vec![self.name.name().clone(), "rowid".into()]),
            source,
        )
    }

    fn returning_context(&self) -> BindingContext {
        let mut context = BindingContext::default();
        let mut add = |i, name, ty| {
            context.entries.insert(
                ColumnBinding::new(self.index, i),
                ResolvedColumn {
                    names: vec![name],
                    ty,
                    optimizer_type: None,
                },
            );
        };
        for (i, (name, ty)) in self.columns.iter().enumerate() {
            add(i as u64, name.clone(), ty.clone());
        }
        if let Some((name, ty)) = &self.virtual_column {
            add(self.columns.len() as u64, (*name).into(), ty.clone());
        }
        context
    }

    fn assignments(
        &self,
        exporter: &mut ExpressionExporter<'_>,
        indexes: &[usize],
        expressions: &[Expression],
    ) -> ExportResult<Box<UpdateSetInfo>> {
        if indexes.len() != expressions.len() {
            return Err(unsupported_feature(
                "The update expressions do not cover the modified columns",
            ));
        }
        let mut set = UpdateSetInfo {
            columns: Vec::new(),
            expressions: Vec::new(),
            condition: None,
        };
        for (&index, value) in indexes.iter().zip(expressions) {
            let (name, _) = self
                .columns
                .get(index)
                .ok_or_else(|| unsupported_feature("Missing update target column"))?;
            set.columns.push(name.clone());
            set.expressions.push(export_assignment(exporter, value)?);
        }
        Ok(Box::new(set))
    }

    fn insert_values(
        &self,
        map: &[Option<usize>],
        defaults: &[Expression],
        mut source: impl FnMut(usize) -> ExportResult<ParsedExpression>,
        client: &crate::context::ClientContext,
    ) -> ExportResult<Vec<ParsedExpression>> {
        let context = BindingContext::default();
        let mut exporter = ExpressionExporter::new(&context).with_client(client);
        let mut values = Vec::with_capacity(self.columns.len());
        for i in 0..self.columns.len() {
            let index = if map.is_empty() {
                Some(i)
            } else {
                *map.get(i)
                    .ok_or_else(|| unsupported_feature("Incomplete INSERT column mapping"))?
            };
            let value = if let Some(index) = index {
                source(index)?
            } else {
                let default = defaults
                    .get(i)
                    .ok_or_else(|| unsupported_feature("Missing column default"))?;
                // Defaults live outside the optimized input projection. Fold
                // casts of literal values just like constants in that projection.
                if let ExpressionKind::Cast(cast) = &default.kind
                    && cast.child.as_constant().is_some()
                    && let Ok(value) = client.evaluator.evaluate_scalar(default)
                {
                    super::expression::export_constant(&default.return_type, &value)?
                } else {
                    exporter.export(default)?
                }
            };
            values.push(value);
        }
        Ok(values)
    }
}

fn export_assignment(
    exporter: &mut ExpressionExporter<'_>,
    expr: &Expression,
) -> ExportResult<ParsedExpression> {
    if matches!(expr.kind, ExpressionKind::Default) {
        Ok(ParsedExpression::new(
            ExpressionType::ValueDefault,
            ParsedExpressionKind::Default,
        ))
    } else {
        exporter.export(expr)
    }
}

pub(super) fn is_write(op: &LogicalOperator) -> bool {
    matches!(
        op.kind,
        LogicalKind::Insert(_) | LogicalKind::Delete(_) | LogicalKind::Update(_) | LogicalKind::MergeInto(_)
    )
}

pub(super) fn returning(kind: &mut QueryNodeKind) -> Option<&mut Vec<ParsedExpression>> {
    match kind {
        QueryNodeKind::Insert(i) => Some(&mut i.returning_list),
        QueryNodeKind::Update(u) => Some(&mut u.returning_list),
        QueryNodeKind::Delete(d) => Some(&mut d.returning_list),
        QueryNodeKind::Merge(m) => Some(&mut m.returning_list),
        _ => None,
    }
}

impl ExportContext<'_> {
    pub(super) fn export_write(
        &mut self,
        op: &LogicalOperator,
        projection: Option<&LogicalOperator>,
    ) -> ExportResult<ExportRelation> {
        let [input] = op.children.as_slice() else {
            return Err(unsupported_feature(
                "A data-modifying statement requires one source relation",
            ));
        };
        let target = Target::from_operator(op)?;
        let projection = if let Some(project) = projection
            && !target.returning
            && super::is_identity_projection(&project.expressions, &Self::create_fields(op)?)
        {
            None
        } else {
            projection
        };
        if target.returning != projection.is_some() {
            return Err(unsupported_feature(
                "A data-modifying operator returning rows cannot be exported",
            ));
        }
        let fields = Self::create_fields(projection.unwrap_or(op))?;
        if matches!(op.kind, LogicalKind::Update(_) | LogicalKind::MergeInto(_)) {
            // Do not let a source alias capture a qualified target reference.
            self.next_alias(target.name.name().as_bytes());
        }
        let mut kind = match &op.kind {
            LogicalKind::Insert(insert) => {
                let query = if insert.column_index_map.is_empty() {
                    let child = self.export(input)?;
                    if child.fields.len() != target.columns.len() {
                        return Err(unsupported_feature(
                            "The INSERT source does not cover the table's physical columns",
                        ));
                    }
                    child.query
                } else {
                    let child = self.export_child(input)?;
                    let plain = plain_scope(&child.relation.query);
                    let mut select = empty_select();
                    let values = target.insert_values(
                        &insert.column_index_map,
                        &insert.bound_defaults,
                        |i| {
                            if i >= child.relation.fields.len() {
                                return Err(unsupported_feature("Missing INSERT input column"));
                            }
                            Ok(child_column(&child, i, plain))
                        },
                        self.client,
                    )?;
                    select.select_list = values
                        .into_iter()
                        .enumerate()
                        .map(|(i, value)| value.with_alias(field_identifier(i)))
                        .collect();
                    if !matches!(input.kind, LogicalKind::DummyScan { .. }) {
                        set_child_scope(&mut select, child, plain);
                    }
                    select_query(select)
                };
                QueryNodeKind::Insert(Box::new(InsertQueryNode {
                    select_statement: Some(Box::new(SelectStatement {
                        node: Box::new(query),
                        named_param_map: roastedduck_common::CaseInsensitiveMap::default(),
                    })),
                    columns: target.names(),
                    returning_list: Vec::new(),
                    on_conflict_info: None,
                    table_ref: None,
                    default_values: false,
                    column_order: InsertColumnOrder::InsertByPosition,
                    qualified_name: target.name.clone(),
                }))
            }
            LogicalKind::Delete(_) => {
                let child = self.export_child(input)?;
                let missing =
                    || unsupported_feature("The deleted row-id column was not found in the exported source");
                let Some(ExpressionKind::ColumnRef(row)) = op.expressions.first().map(|e| &e.kind) else {
                    return Err(missing());
                };
                let i = child
                    .relation
                    .fields
                    .iter()
                    .position(|field| field.binding == row.binding)
                    .ok_or_else(missing)?;
                let plain = plain_scope(&child.relation.query);
                let mut select = empty_select();
                select
                    .select_list
                    .push(child_column(&child, i, plain).with_alias(field_identifier(i)));
                set_child_scope(&mut select, child, plain);
                let condition = ParsedExpression::new(
                    ExpressionType::Subquery,
                    ParsedExpressionKind::Subquery(SubqueryExpression {
                        subquery_type: SubqueryType::Any,
                        subquery: Box::new(SelectStatement {
                            node: Box::new(select_query(select)),
                            named_param_map: roastedduck_common::CaseInsensitiveMap::default(),
                        }),
                        child: Some(Box::new(column(vec!["rowid".into()]))),
                        comparison_type: ExpressionType::CompareEqual,
                    }),
                );
                QueryNodeKind::Delete(DeleteQueryNode {
                    table: Box::new(target.table()),
                    condition: Some(Box::new(condition)),
                    using_clauses: Vec::new(),
                    returning_list: Vec::new(),
                })
            }
            LogicalKind::Update(update) => {
                let child = self.export_child(input)?;
                let row = child
                    .relation
                    .fields
                    .len()
                    .checked_sub(1)
                    .ok_or_else(|| unsupported_feature("Missing update row id"))?;
                let context = binding_context(&[(&child, false)]);
                let mut exporter = ExpressionExporter::new(&context).with_client(self.client);
                let mut set = target.assignments(&mut exporter, &update.columns, &op.expressions)?;
                set.condition = Some(Box::new(target.match_row(child_column(&child, row, false))));
                QueryNodeKind::Update(UpdateQueryNode {
                    table: Box::new(target.table()),
                    from_table: Some(Box::new(create_subquery(child))),
                    set_info: set,
                    returning_list: Vec::new(),
                    prioritize_table_when_binding: false,
                })
            }
            LogicalKind::MergeInto(merge) => self.export_merge(&target, merge, input)?,
            _ => return Err(unsupported_feature("Expected a data-modifying statement")),
        };
        if let Some(project) = projection {
            let context = target.returning_context();
            let mut exporter = ExpressionExporter::new(&context).with_client(self.client);
            let list = returning(&mut kind).ok_or_else(|| unsupported_feature("Missing RETURNING clause"))?;
            for expr in &project.expressions {
                let mut exported = exporter.export(expr)?;
                if !expr.alias.is_empty() {
                    exported.alias.clone_from(&expr.alias);
                }
                list.push(exported);
            }
        }
        Ok(ExportRelation {
            query: QueryNode {
                kind,
                modifiers: Vec::new(),
                cte_map: roastedduck_ast::CommonTableExpressionMap::default(),
            },
            fields,
        })
    }

    fn export_merge(
        &mut self,
        target: &Target,
        merge: &crate::operator::LogicalMergeInto,
        input: &LogicalOperator,
    ) -> ExportResult<QueryNodeKind> {
        if merge
            .actions
            .contains_key(&MergeActionCondition::WhenNotMatchedBySource)
        {
            return Err(unsupported_feature(
                "WHEN NOT MATCHED BY SOURCE actions cannot be keyed by the exported row id",
            ));
        }
        let child = self.export_child(input)?;
        if child.relation.fields.len().checked_sub(1) != Some(merge.row_id_start) {
            return Err(unsupported_feature(
                "The merged row-id column was not found in the exported source",
            ));
        }
        let key = target.match_row(child_column(&child, merge.row_id_start, false));
        let context = binding_context(&[(&child, false)]);
        let mut exporter = ExpressionExporter::new(&context).with_client(self.client);
        let mut node = MergeQueryNode {
            target: Box::new(target.table()),
            source: Box::new(create_subquery(child)),
            join_condition: Some(Box::new(key)),
            using_columns: Vec::new(),
            actions: roastedduck_common::OrderedMap::default(),
            returning_list: Vec::new(),
        };
        for (&condition, bound) in &merge.actions {
            let mut actions = Vec::new();
            for item in bound {
                let mut action = MergeIntoAction {
                    action_type: item.action_type,
                    condition: item
                        .condition
                        .as_ref()
                        .map(|e| exporter.export(e).map(Box::new))
                        .transpose()?,
                    update_info: None,
                    insert_columns: Vec::new(),
                    expressions: Vec::new(),
                    column_order: InsertColumnOrder::InsertByPosition,
                    default_values: false,
                    exclude_columns: std::collections::BTreeSet::default(),
                };
                match item.action_type {
                    MergeActionType::MergeUpdate => {
                        let set = target.assignments(&mut exporter, &item.columns, &item.expressions)?;
                        if set.columns.is_empty() {
                            action.action_type = MergeActionType::MergeDoNothing;
                        } else {
                            action.update_info = Some(set);
                        }
                    }
                    MergeActionType::MergeInsert => {
                        action.insert_columns = target.names();
                        action.expressions = target.insert_values(
                            &item.column_index_map,
                            &merge.bound_defaults,
                            |i| {
                                let expr = item
                                    .expressions
                                    .get(i)
                                    .ok_or_else(|| unsupported_feature("Missing MERGE input column"))?;
                                export_assignment(&mut exporter, expr)
                            },
                            self.client,
                        )?;
                    }
                    MergeActionType::MergeError => {
                        action.expressions = item
                            .expressions
                            .iter()
                            .map(|e| exporter.export(e))
                            .collect::<ExportResult<_>>()?;
                    }
                    MergeActionType::MergeDoNothing | MergeActionType::MergeDelete => {}
                }
                actions.push(action);
            }
            node.actions.insert(condition, actions);
        }
        Ok(QueryNodeKind::Merge(Box::new(node)))
    }
}
