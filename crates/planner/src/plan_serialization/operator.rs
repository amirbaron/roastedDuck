//! Reconstruct operators, their children and the catalog entries used by mutations.

use super::{
    Error, ExpressionType, Input, LogicalKind, LogicalOperator, LogicalType, OptionalIdx, PlanReader, Result,
    items, list, object, optional, pointer,
};
use crate::expression::BoundOrderModifier;
use crate::{BoundLimitNode, Expression, LimitNodeType, LogicalOperatorType};

fn column_index_map(d: Input<'_>, id: u16) -> Result<Vec<Option<usize>>> {
    let map: Vec<u64> = d.read_object_property(id, "column_index_map", |d| {
        d.read_property(100, "internal_vector")
    })?;
    Ok(map
        .into_iter()
        .map(|index| (index != u64::MAX).then_some(index as usize))
        .collect())
}

impl PlanReader<'_> {
    fn limit(&self, d: Input<'_>) -> Result<BoundLimitNode> {
        let kind = d.read_property(100, "type")?;
        let integer = d.read_property_with_default(101, "constant_integer")?;
        let percentage = d.read_property(102, "constant_percentage")?;
        Ok(match kind {
            LimitNodeType::Unset => BoundLimitNode::Unset,
            LimitNodeType::ConstantValue => BoundLimitNode::ConstantValue(integer),
            LimitNodeType::ConstantPercentage => BoundLimitNode::ConstantPercentage(percentage),
            LimitNodeType::ExpressionValue => {
                BoundLimitNode::ExpressionValue(Box::new(self.child(d, 103, "expression")?))
            }
            LimitNodeType::ExpressionPercentage => {
                BoundLimitNode::ExpressionPercentage(Box::new(self.child(d, 103, "expression")?))
            }
        })
    }

    fn modify(
        &self,
        d: Input<'_>,
        ty: LogicalOperatorType,
        expressions: &mut Vec<Expression>,
    ) -> Result<LogicalKind> {
        use crate::operator::{LogicalDelete, LogicalInsert, LogicalUpdate};
        use roastedduck_ast::{CreateInfo, CreateInfoKind, OnConflictAction};
        use roastedduck_catalog::{CatalogType, EntryKind};
        let context = self
            .context
            .ok_or_else(|| Error::not_implemented("A catalog is required for mutations"))?;
        let info: CreateInfo = d.read_property(200, "table_info")?;
        let CreateInfoKind::Table(definition) = &info.kind else {
            return Err(Error::serialization("Expected mutation table info"));
        };
        let found = context
            .get_entry(
                &info.catalog,
                &info.schema,
                CatalogType::Table,
                &definition.table,
                true,
            )?
            .ok_or_else(|| Error::serialization("Mutation table not found"))?;
        let EntryKind::Table(entry) = &found.entry.kind else {
            return Err(Error::serialization("Expected mutation target to be a table"));
        };
        // Rebind checks and generated columns against the current catalog. They
        // are not encoded as part of the logical mutation's expression list.
        let mut binder = crate::Binder::new(std::sync::Arc::new(context.clone()))?;
        let bound_constraints = crate::binder::statement::bind_constraints(
            &mut crate::binder::BindScope::root(&mut binder),
            &definition.table,
            entry,
        )?;
        let table = found.entry;
        let catalog = found.catalog;
        let schema = found.schema;
        if ty == LogicalOperatorType::LogicalMergeInto {
            let table_index = d.read_property_with_default(201, "table_index")?;
            let bound_defaults = self.expressions(d, 202, "bound_defaults")?;
            let row_id_start = d.read_property_with_default::<u64>(203, "row_id_start")? as usize;
            let source_marker = d
                .read_property::<OptionalIdx>(204, "source_marker")?
                .0
                .map(|n| n as usize);
            let mut actions = std::collections::BTreeMap::new();
            for (condition, entries) in items(d, 205, "actions", |d| {
                object(d, |d| {
                    let condition = d.read_property(0, "key")?;
                    let entries = items(d, 1, "value", |d| {
                        pointer(d, |d| {
                            Ok(crate::operator::BoundMergeIntoAction {
                                action_type: d.read_property(200, "action_type")?,
                                condition: optional(d, 201, "condition", |d| {
                                    pointer(d, |d| self.expression(d))
                                })?,
                                columns: d
                                    .read_property_with_default::<Vec<u64>>(202, "columns")?
                                    .into_iter()
                                    .map(|n| n as usize)
                                    .collect(),
                                expressions: self.expressions(d, 203, "expressions")?,
                                column_index_map: if d.can_deserialize_property(204, "column_index_map")? {
                                    column_index_map(d, 204)?
                                } else {
                                    Vec::new()
                                },
                                update_is_del_and_insert: d
                                    .read_property_with_default(205, "update_is_del_and_insert")?,
                            })
                        })
                    })?;
                    Ok((condition, entries))
                })
            })? {
                if actions.insert(condition, entries).is_some() {
                    return Err(Error::serialization("Duplicate MERGE condition"));
                }
            }
            return Ok(LogicalKind::MergeInto(Box::new(
                crate::operator::LogicalMergeInto {
                    table,
                    catalog,
                    schema,
                    table_index,
                    bound_defaults,
                    row_id_start,
                    source_marker,
                    bound_constraints,
                    actions,
                    return_chunk: d.read_property_with_default(206, "return_chunk")?,
                    delete_return_columns: d.read_property_with_default(207, "delete_return_columns")?,
                },
            )));
        }
        if ty == LogicalOperatorType::LogicalInsert {
            let values = items(d, 201, "insert_values", |d| {
                list(d, |d| pointer(d, |d| self.expression(d)))
            })?;
            if !values.is_empty() {
                return Err(Error::not_implemented("Serialized inline INSERT rows"));
            }
            let column_index_map = column_index_map(d, 202)?;
            let expected_types = d.read_property_with_default(203, "expected_types")?;
            let table_index = d.read_property_with_default(204, "table_index")?;
            let return_chunk = d.read_property_with_default(205, "return_chunk")?;
            let bound_defaults = self.expressions(d, 206, "bound_defaults")?;
            if d.read_property::<OnConflictAction>(207, "action_type")? != OnConflictAction::Throw {
                return Err(Error::not_implemented("Serialized INSERT conflict action"));
            }
            *expressions = self.expressions(d, 217, "expressions")?;
            return Ok(LogicalKind::Insert(Box::new(LogicalInsert {
                table,
                catalog,
                schema,
                table_index,
                column_index_map,
                expected_types,
                bound_defaults,
                bound_constraints,
                return_chunk,
            })));
        }
        let table_index = d.read_property_with_default(201, "table_index")?;
        let return_chunk = d.read_property_with_default(202, "return_chunk")?;
        *expressions = self.expressions(d, 203, "expressions")?;
        if ty == LogicalOperatorType::LogicalDelete {
            return Ok(LogicalKind::Delete(Box::new(LogicalDelete {
                table,
                catalog,
                schema,
                table_index,
                bound_constraints,
                return_chunk,
                return_columns: d.read_property_with_default(204, "return_columns")?,
            })));
        }
        let columns = d
            .read_property_with_default::<Vec<u64>>(204, "columns")?
            .into_iter()
            .map(|c| c as usize)
            .collect();
        Ok(LogicalKind::Update(Box::new(LogicalUpdate {
            table,
            catalog,
            schema,
            bound_constraints,
            table_index,
            return_chunk,
            columns,
            bound_defaults: self.expressions(d, 205, "bound_defaults")?,
            update_is_del_and_insert: d.read_property_with_default(206, "update_is_del_and_insert")?,
            capture_old_rows: d.read_property_with_default(207, "capture_old_rows")?,
        })))
    }

    fn secure_view(&self, d: Input<'_>) -> Result<LogicalKind> {
        use crate::operator::{LogicalSecureView, SecureViewSource};
        let view_name = d.read_property_with_default(200, "view_name")?;
        let pushed_filters = d.read_property_with_default(201, "pushed_filters")?;
        let has_source: bool = d.read_property_with_default(202, "has_source")?;
        let name = d.read_property_with_explicit_default(
            203,
            "source_name",
            roastedduck_ast::QualifiedName::default(),
        )?;
        let types = d.read_property_with_default(204, "source_types")?;
        if d.read_property_with_default::<bool>(205, "has_at_clause")? {
            return Err(Error::not_implemented(
                "Secure views with an AT clause require a time-travel catalog",
            ));
        }
        d.read_property_with_default::<super::ByteString>(206, "at_unit")?;
        d.read_property_with_explicit_default(207, "at_value", roastedduck_types::Value::default())?;
        let bindings = items(d, 208, "output_bindings", |d| object(d, super::expression::binding))?;
        let expressions = self.expressions(d, 209, "output_expressions")?;
        let filters = self.expressions(d, 210, "source_filters")?;
        if bindings.len() != expressions.len() {
            return Err(Error::serialization("Inconsistent secure view output mapping"));
        }
        let source = has_source.then(|| SecureViewSource {
            name,
            types,
            outputs: bindings.into_iter().zip(expressions).collect(),
            filters,
        });
        Ok(LogicalKind::SecureView(Box::new(LogicalSecureView {
            view_name,
            pushed_filters,
            source,
            propagate_statistics: false,
        })))
    }

    fn pivot(&self, d: Input<'_>) -> Result<LogicalKind> {
        let pivot_index = d.read_property_with_default(200, "pivot_index")?;
        let info = d.read_object_property(201, "bound_pivot", |d| {
            Ok(crate::operator::BoundPivotInfo {
                group_count: d.read_property_with_default(100, "group_count")?,
                types: d.read_property_with_default(101, "types")?,
                pivot_values: d.read_property_with_default(102, "pivot_values")?,
                aggregates: self.expressions(d, 103, "aggregates")?,
            })
        })?;
        let n = info.aggregates.len();
        if n == 0
            || !info.pivot_values.len().is_multiple_of(n)
            || info.group_count.checked_add(info.pivot_values.len() as u64) != Some(info.types.len() as u64)
            || !info
                .aggregates
                .iter()
                .all(|e| matches!(e.kind, crate::ExpressionKind::Aggregate(_)))
        {
            return Err(Error::serialization("Inconsistent PIVOT layout"));
        }
        Ok(LogicalKind::Pivot { pivot_index, bound_pivot: Box::new(info) })
    }

    pub(super) fn operator(&self, d: Input<'_>) -> Result<LogicalOperator> {
        use LogicalOperatorType as T;
        let operator_type = d.read_property(100, "type")?;
        let mut children = items(d, 101, "children", |d| pointer(d, |d| self.operator(d)))?;
        let mut expressions = Vec::new();
        let kind = match operator_type {
            T::LogicalSecureView => self.secure_view(d)?,
            T::LogicalPivot => self.pivot(d)?,
            T::LogicalProjection => {
                let table_index = d.read_property_with_default(200, "table_index")?;
                expressions = self.expressions(d, 201, "expressions")?;
                LogicalKind::Projection { table_index }
            }
            T::LogicalFilter => {
                expressions = self.expressions(d, 200, "expressions")?;
                LogicalKind::Filter {
                    projection_map: d.read_property_with_default(201, "projection_map")?,
                }
            }
            T::LogicalOrderBy => LogicalKind::Order {
                orders: self.orders(d, 200)?,
                projection_map: d.read_property_with_default(201, "projections")?,
            },
            T::LogicalLimit => LogicalKind::Limit {
                limit: d.read_object_property(200, "limit_val", |d| self.limit(d))?,
                offset: d.read_object_property(201, "offset_val", |d| self.limit(d))?,
                unpruned_offset: d
                    .read_property_with_explicit_default(202, "unpruned_offset", OptionalIdx(None))?
                    .0,
            },
            T::LogicalTopN => LogicalKind::TopN {
                orders: self.orders(d, 200)?,
                limit: d.read_property_with_default(201, "limit")?,
                offset: d.read_property_with_default(202, "offset")?,
                unpruned_offset: d
                    .read_property_with_explicit_default(203, "unpruned_offset", OptionalIdx(None))?
                    .0,
                dynamic_filter: None,
            },
            T::LogicalDistinct => LogicalKind::Distinct {
                distinct_type: d.read_property(200, "distinct_type")?,
                distinct_targets: self.expressions(d, 201, "distinct_targets")?,
                order_by: optional(d, 202, "order_by", |d| {
                    pointer(d, |d| {
                        Ok(BoundOrderModifier {
                            orders: self.orders(d, 100)?,
                        })
                    })
                })?,
            },
            T::LogicalSample => LogicalKind::Sample {
                sample_options: Box::new(d.read_property(200, "sample_options")?),
            },
            T::LogicalCopyToFile => self.copy_to_file(d)?,
            T::LogicalGet => self.scan(d)?,
            T::LogicalDummyScan => LogicalKind::DummyScan {
                table_index: d.read_property_with_default(200, "table_index")?,
            },
            T::LogicalExpressionGet => LogicalKind::ExpressionGet {
                table_index: d.read_property_with_default(200, "table_index")?,
                expr_types: d.read_property_with_default(201, "expr_types")?,
                expressions: items(d, 202, "expressions", |d| {
                    list(d, |d| pointer(d, |d| self.expression(d)))
                })?,
            },
            T::LogicalEmptyResult => LogicalKind::EmptyResult {
                return_types: d.read_property_with_default(200, "return_types")?,
                bindings: items(d, 201, "bindings", |d| object(d, super::expression::binding))?,
            },
            T::LogicalDelimGet => LogicalKind::DelimGet {
                table_index: d.read_property_with_default(200, "table_index")?,
                chunk_types: d.read_property_with_default(201, "chunk_types")?,
            },
            T::LogicalWindow => {
                let window_index = d.read_property_with_default(200, "window_index")?;
                expressions = self.expressions(d, 201, "expressions")?;
                LogicalKind::Window { window_index }
            }
            T::LogicalUnnest => {
                let unnest_index = d.read_property_with_default(200, "unnest_index")?;
                expressions = self.expressions(d, 201, "expressions")?;
                LogicalKind::Unnest { unnest_index }
            }
            T::LogicalAggregateAndGroupBy => {
                expressions = self.expressions(d, 200, "expressions")?;
                LogicalKind::Aggregate(Box::new(crate::operator::LogicalAggregate {
                    group_index: d.read_property_with_default(201, "group_index")?,
                    aggregate_index: d.read_property_with_default(202, "aggregate_index")?,
                    groupings_index: d.read_property_with_default(203, "groupings_index")?,
                    groups: self.expressions(d, 204, "groups")?,
                    grouping_sets: d.read_property_with_default(205, "grouping_sets")?,
                    grouping_functions: d.read_property_with_default(206, "grouping_functions")?,
                    distinct_validity: d.read_property_with_explicit_default(
                        207,
                        "distinct_validity",
                        crate::TupleDataValidityType::CanHaveNullValues,
                    )?,
                    group_stats: Vec::new(),
                }))
            }
            T::LogicalComparisonJoin | T::LogicalDelimJoin | T::LogicalAsofJoin => {
                let mut join = crate::operator::LogicalComparisonJoin::new(
                    d.read_property(200, "join_type")?,
                    operator_type,
                );
                join.mark_index = d.read_property_with_default(201, "mark_index")?;
                join.left_projection_map = d.read_property_with_default(202, "left_projection_map")?;
                join.right_projection_map = d.read_property_with_default(203, "right_projection_map")?;
                let mut predicates = Vec::new();
                let conditions = items(d, 204, "conditions", |d| {
                    object(d, |d| {
                        let left = self.child(d, 100, "left")?;
                        let right = optional(d, 101, "right", |d| pointer(d, |d| self.expression(d)))?;
                        let comparison = d.read_property(102, "comparison")?;
                        Ok((left, right, comparison))
                    })
                })?;
                for (left, right, comparison) in conditions {
                    match right {
                        Some(right) if comparison != ExpressionType::Invalid => {
                            join.conditions.push(crate::operator::JoinCondition {
                                left,
                                right,
                                comparison,
                            });
                        }
                        None if comparison == ExpressionType::Invalid => predicates.push(left),
                        _ => return Err(Error::serialization("Invalid serialized join condition")),
                    }
                }
                join.mark_types = d.read_property_with_default(205, "mark_types")?;
                join.duplicate_eliminated_columns =
                    self.expressions(d, 206, "duplicate_eliminated_columns")?;
                join.delim_flipped = d.read_property_with_default(207, "delim_flipped")?;
                if let Some(predicate) =
                    optional(d, 208, "predicate", |d| pointer(d, |d| self.expression(d)))?
                {
                    predicates.push(predicate);
                }
                join.predicate = match predicates.len() {
                    0 | 1 => predicates.pop(),
                    _ => Some(Expression::conjunction(
                        ExpressionType::ConjunctionAnd,
                        predicates,
                    )),
                };
                LogicalKind::ComparisonJoin(Box::new(join))
            }
            T::LogicalAnyJoin => LogicalKind::AnyJoin {
                join_type: d.read_property(200, "join_type")?,
                mark_index: d.read_property_with_default(201, "mark_index")?,
                left_projection_map: d.read_property_with_default(202, "left_projection_map")?,
                right_projection_map: d.read_property_with_default(203, "right_projection_map")?,
                condition: Box::new(self.child(d, 204, "condition")?),
            },
            T::LogicalCteRef => LogicalKind::CteRef {
                table_index: d.read_property_with_default(200, "table_index")?,
                cte_index: d.read_property_with_default(201, "cte_index")?,
                chunk_types: d.read_property_with_default(202, "chunk_types")?,
                bound_columns: d.read_property_with_default(203, "bound_columns")?,
                correlated_columns: d.read_property_with_default(204, "correlated_columns")?,
                is_recurring: d.read_property_with_default(205, "is_recurring")?,
            },
            T::LogicalMaterializedCte => LogicalKind::MaterializedCte {
                table_index: d.read_property_with_default(200, "table_index")?,
                column_count: d.read_property_with_default(201, "column_count")?,
                ctename: d.read_property_with_default(202, "ctename")?,
                materialize: d.read_property_with_explicit_default(
                    203,
                    "materialize",
                    roastedduck_ast::CteMaterialize::CteMaterializeDefault,
                )?,
                correlated_columns: crate::binder::CorrelatedColumns::default(),
                filter_dependency: None,
            },
            T::LogicalRecursiveCte => {
                let union_all = d.read_property_with_default(200, "union_all")?;
                let ctename = d.read_property_with_default(201, "ctename")?;
                let table_index = d.read_property_with_default(202, "table_index")?;
                let column_count = d.read_property_with_default(203, "column_count")?;
                let key_targets = self.expressions(d, 204, "key_targets")?;
                let ref_recurring = d.read_property_with_default(205, "ref_recurring")?;
                let payload_aggregates = self.expressions(d, 206, "payload_aggregates")?;
                // The input layout is recovered from the anchor when resolving types.
                let internal_types: Vec<LogicalType> = d.read_property_with_default(207, "internal_types")?;
                if !internal_types.is_empty() && internal_types.len() as u64 != column_count {
                    return Err(Error::serialization("Incorrect recursive CTE input column count"));
                }
                LogicalKind::RecursiveCte {
                    union_all,
                    ctename,
                    table_index,
                    column_count,
                    key_targets,
                    ref_recurring,
                    payload_aggregates,
                    default_collation: self
                        .context
                        .map(|ctx| ctx.config.default_collation.clone())
                        .unwrap_or_default(),
                    correlated_columns: crate::binder::CorrelatedColumns::default(),
                }
            }
            T::LogicalChunkGet => {
                let table_index = d.read_property_with_default(200, "table_index")?;
                let chunk_types: Vec<LogicalType> = d.read_property_with_default(201, "chunk_types")?;
                let source: roastedduck_types::ColumnDataCollection = d.read_property(202, "collection")?;
                let ids: Vec<u64> = d.read_property_with_explicit_default(
                    203,
                    "column_ids",
                    (0..chunk_types.len() as u64).collect(),
                )?;
                if source.types() != chunk_types || ids.iter().any(|&id| id >= chunk_types.len() as u64) {
                    return Err(Error::serialization(
                        "Inconsistent materialized scan column types",
                    ));
                }
                LogicalKind::ChunkGet {
                    table_index,
                    chunk_types,
                    column_ids: ids,
                    collection: source.chunks().clone(),
                }
            }
            T::LogicalVacuum => {
                let roastedduck_ast::ParseInfo::Vacuum(info) = d.read_property(200, "info")? else {
                    return Err(Error::serialization("Missing VACUUM information"));
                };
                let pairs = items(d, 201, "column_id_map", |d| {
                    object(d, |d| {
                        Ok((
                            d.read_property::<u64>(0, "key")? as usize,
                            d.read_property::<u64>(1, "value")? as usize,
                        ))
                    })
                })?;
                let mut column_id_map = vec![usize::MAX; pairs.len()];
                for (key, value) in pairs {
                    let slot = column_id_map
                        .get_mut(key)
                        .ok_or_else(|| Error::serialization("Invalid VACUUM column position"))?;
                    if *slot != usize::MAX {
                        return Err(Error::serialization("Duplicate VACUUM column position"));
                    }
                    *slot = value;
                }
                let mut input = children.first();
                while let Some([child]) = input.map(|op| op.children.as_slice()) {
                    input = Some(child);
                }
                let table = match input.map(|op| &op.kind) {
                    Some(LogicalKind::Get(get)) => get.table.clone(),
                    _ => None,
                }
                .ok_or_else(|| Error::serialization("Missing VACUUM scan"))?;
                LogicalKind::Vacuum(Box::new(crate::operator::LogicalVacuum {
                    table,
                    column_id_map,
                    info,
                }))
            }
            T::LogicalCreateIndex => {
                let ctx = self
                    .context
                    .ok_or_else(|| Error::not_implemented("A catalog is required for CREATE INDEX"))?;
                let info: roastedduck_ast::CreateInfo = d.read_property(200, "info")?;
                let roastedduck_ast::CreateInfoKind::Index(index) = &info.kind else {
                    return Err(Error::serialization("Expected CREATE INDEX information"));
                };
                let unbound_expressions = self.expressions(d, 201, "unbound_expressions")?;
                let scan = children
                    .pop()
                    .ok_or_else(|| Error::serialization("Missing index scan"))?;
                let table = match &scan.kind {
                    LogicalKind::Get(get) => get.table.clone(),
                    _ => None,
                }
                .ok_or_else(|| Error::serialization("Expected a native index scan"))?;
                let expressions = crate::binder::statement::bind_index_expressions(
                    std::sync::Arc::new(ctx.clone()),
                    &table,
                    index,
                )?;
                LogicalKind::CreateIndex(Box::new(crate::operator::LogicalCreateIndex {
                    info,
                    table,
                    expressions,
                    unbound_expressions,
                    scan: Box::new(scan),
                }))
            }
            T::LogicalAlter => {
                let ctx = self
                    .context
                    .ok_or_else(|| Error::not_implemented("A catalog is required for ALTER"))?;
                let roastedduck_ast::ParseInfo::Alter(mut info) = d.read_property(200, "info")? else {
                    return Err(Error::serialization("Expected ALTER information"));
                };
                let mut binder = crate::Binder::new(std::sync::Arc::new(ctx.clone()))?;
                let bound = crate::binder::statement::bind_alter(
                    &mut crate::binder::BindScope::root(&mut binder),
                    &mut info,
                )?;
                bound.plan.kind
            }
            T::LogicalExport => self.export(d)?,
            T::LogicalCreateTable => {
                let info: roastedduck_ast::CreateInfo = d.read_property(200, "info")?;
                if !matches!(&info.kind, roastedduck_ast::CreateInfoKind::Table(_)) {
                    return Err(Error::serialization("Expected CREATE TABLE data"));
                }
                LogicalKind::CreateTable(Box::new(crate::operator::BoundCreateTableInfo {
                    catalog: info.catalog.clone(),
                    schema: info.schema.clone(),
                    info,
                }))
            }
            T::LogicalCreateSchema
            | T::LogicalCreateType
            | T::LogicalCreateSequence
            | T::LogicalCreateView
            | T::LogicalCreateMacro => LogicalKind::Create {
                operator_type,
                info: Box::new(d.read_property(200, "info")?),
            },
            T::LogicalDrop
            | T::LogicalConnect
            | T::LogicalDisconnect
            | T::LogicalAttach
            | T::LogicalDetach
            | T::LogicalLoad
            | T::LogicalTransaction => {
                use roastedduck_ast::ParseInfo;
                match (operator_type, d.read_property(200, "info")?) {
                    (T::LogicalDrop, ParseInfo::Drop(info))
                        if info.catalog_type == roastedduck_ast::CatalogType::PreparedStatement =>
                    {
                        LogicalKind::Deallocate { name: info.name }
                    }
                    (T::LogicalDrop, ParseInfo::Drop(info)) => LogicalKind::Drop(info),
                    (T::LogicalConnect, ParseInfo::Connect(info)) => LogicalKind::Connect(Box::new(info)),
                    (T::LogicalDisconnect, ParseInfo::Disconnect) => LogicalKind::Disconnect,
                    (T::LogicalAttach, ParseInfo::Attach(info)) => LogicalKind::Attach(info),
                    (T::LogicalDetach, ParseInfo::Detach(info)) => LogicalKind::Detach(info),
                    (T::LogicalLoad, ParseInfo::Load(info)) => LogicalKind::Load(info),
                    (T::LogicalTransaction, ParseInfo::Transaction(info)) => {
                        LogicalKind::Transaction { info }
                    }
                    _ => return Err(Error::serialization("Mismatched statement metadata")),
                }
            }
            T::LogicalInsert | T::LogicalDelete | T::LogicalUpdate | T::LogicalMergeInto => {
                self.modify(d, operator_type, &mut expressions)?
            }
            T::LogicalSet => LogicalKind::Set {
                name: d.read_property_with_default(200, "name")?,
                value: d.read_property(201, "value")?,
                scope: d.read_property(202, "scope")?,
            },
            T::LogicalReset => LogicalKind::Reset {
                name: d.read_property_with_default(200, "name")?,
                scope: d.read_property(201, "scope")?,
            },
            T::LogicalCrossProduct => LogicalKind::CrossProduct,
            T::LogicalPositionalJoin => LogicalKind::PositionalJoin,
            T::LogicalUnion | T::LogicalExcept | T::LogicalIntersect => LogicalKind::SetOperation {
                operator_type,
                table_index: d.read_property_with_default(200, "table_index")?,
                column_count: d.read_property_with_default(201, "column_count")?,
                setop_all: d.read_property_with_explicit_default(202, "setop_all", true)?,
                allow_out_of_order: d.read_property_with_explicit_default(203, "allow_out_of_order", true)?,
            },
            _ => {
                return Err(Error::not_implemented(format!(
                    "Binary plan reader for {operator_type:?}"
                )));
            }
        };
        Ok(LogicalOperator::new(kind)
            .with_children(children)
            .with_expressions(expressions))
    }
}
