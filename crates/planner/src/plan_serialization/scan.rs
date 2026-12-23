//! Restore logical scans by looking up the table or rebinding the serialized
//! table function with its own arguments. Never rerun the original SQL.

use std::sync::Arc;

use roastedduck_ast::SchemaKey;
use roastedduck_catalog::{CatalogType, EntryKind};
use roastedduck_function::{TableFunction, TableFunctionBindInput};
use roastedduck_storage::table_filter::SelectivityOptionalFilter;
use roastedduck_storage::{TableFilter, TableFilterSet, TableFilterType};
use roastedduck_types::{Value, compare::CompareOp};

use super::{
    ByteString, Error, ExpressionType, FunctionHeader, Input, LogicalKind, LogicalType, OptionalIdx,
    PlanReader, QualifiedName, Result, items, object, optional, pointer,
};
use crate::function_binder::FunctionBinder;
use crate::operator::{ColumnIndex, ExpressionTableFilter, FileFilterInfo, LogicalGet};

impl PlanReader<'_> {
    fn filter(&self, d: Input<'_>) -> Result<TableFilter> {
        use TableFilterType as T;
        let kind = d.read_property(100, "filter_type")?;
        Ok(match kind {
            T::ConstantComparison => TableFilter::ConstantComparison {
                op: match d.read_property(200, "comparison_type")? {
                    ExpressionType::CompareEqual => CompareOp::Equal,
                    ExpressionType::CompareNotequal => CompareOp::NotEqual,
                    ExpressionType::CompareLessthan => CompareOp::LessThan,
                    ExpressionType::CompareLessthanorequalto => CompareOp::LessThanOrEqual,
                    ExpressionType::CompareGreaterthan => CompareOp::GreaterThan,
                    ExpressionType::CompareGreaterthanorequalto => CompareOp::GreaterThanOrEqual,
                    _ => return Err(Error::serialization("Invalid constant-filter comparison")),
                },
                constant: d.read_property(201, "constant")?,
            },
            // As in DuckDB, a runtime filter has no bound comparison until
            // a build side publishes one in the new execution.
            T::DynamicFilter => TableFilter::Dynamic(Arc::default()),
            T::IsNull => TableFilter::IsNull,
            T::IsNotNull => TableFilter::IsNotNull,
            T::ConjunctionAnd | T::ConjunctionOr => {
                let children = items(d, 200, "child_filters", |d| pointer(d, |d| self.filter(d)))?;
                if kind == T::ConjunctionAnd {
                    TableFilter::And(children)
                } else {
                    TableFilter::Or(children)
                }
            }
            T::StructExtract => TableFilter::StructExtract {
                child_index: d.read_property_with_default::<u64>(200, "child_idx")? as usize,
                child_name: d.read_property_with_default(201, "child_name")?,
                child_filter: Box::new(
                    optional(d, 202, "child_filter", |d| pointer(d, |d| self.filter(d)))?
                        .ok_or_else(|| Error::serialization("Missing struct filter"))?,
                ),
            },
            T::InFilter => TableFilter::In(d.read_property_with_default(200, "values")?),
            T::ExpressionFilter => TableFilter::Expression(Arc::new(ExpressionTableFilter {
                expression: self.child(d, 200, "expr")?,
            })),
            T::OptionalFilter => {
                let child = optional(d, 200, "child_filter", |d| pointer(d, |d| self.filter(d)))?;
                let threshold: Option<f32> = d.read_optional(201, "selectivity_threshold")?;
                let check_n: Option<u64> = d.read_optional(202, "n_vectors_to_check")?;
                if threshold.is_some() || check_n.is_some() {
                    let child = child.ok_or_else(|| Error::serialization("Missing selectivity filter"))?;
                    TableFilter::SelectivityOptional(Box::new(SelectivityOptionalFilter::new(
                        child,
                        threshold.unwrap_or_default(),
                        check_n.unwrap_or_default(),
                    )))
                } else {
                    TableFilter::Optional(child.map(Box::new))
                }
            }
            T::BloomFilter => return Err(Error::not_implemented(format!("Binary scan filter for {kind:?}"))),
        })
    }

    fn filters(&self, d: Input<'_>) -> Result<TableFilterSet> {
        let mut filters = TableFilterSet::default();
        for (column, filter) in items(d, 100, "filters", |d| {
            object(d, |d| {
                let column = d.read_property::<u64>(0, "key")? as usize;
                d.on_property_begin(1, "value")?;
                let filter = pointer(d, |d| self.filter(d))?;
                d.on_property_end()?;
                Ok((column, filter))
            })
        })? {
            filters.push_filter(column, filter);
        }
        Ok(filters)
    }

    pub(super) fn scan(&self, d: Input<'_>) -> Result<LogicalKind> {
        let ctx = self
            .context
            .ok_or_else(|| Error::not_implemented("A catalog is required for a table scan"))?;
        let table_index = d.read_property(200, "table_index")?;
        let returned_types: Vec<LogicalType> = d.read_property(201, "returned_types")?;
        let names = d.read_property(202, "names")?;
        let legacy_ids: Vec<u64> = d.read_property_with_default(203, "column_ids")?;
        let projection_ids = d.read_property(204, "projection_ids")?;
        let table_filters = d.read_object_property(205, "table_filters", |d| self.filters(d))?;
        let call = FunctionHeader::read(d)?;
        let mut table = None;
        let mut table_schema = None;
        let mut is_create_index = false;
        let mut parameters = Vec::new();
        let mut named_parameters = Vec::new();
        let mut input_table_types = Vec::new();
        let mut input_table_names = Vec::new();
        let mut restored = None;
        let function = if call.has_data && call.name.name() != "seq_scan" {
            let found = call.entry(ctx, CatalogType::TableFunction)?;
            let EntryKind::TableFunction(functions) = &found.entry.kind else {
                return Err(Error::serialization("Expected a table function"));
            };
            let positional = call.arguments.len() - call.names.len();
            let function = FunctionBinder::new(ctx)
                .bind_table_function_overload(functions, &call.arguments[..positional])??;
            let decode = function.deserialize.ok_or_else(|| {
                Error::not_implemented(roastedduck_common::byte_format!(
                    "Binary table bind data for {}",
                    call.name.name()
                ))
            })?;
            restored = Some(d.read_object_property(504, "function_data", |d| decode(d, ctx))?);
            function
        } else if call.has_data {
            let (name, create_index) = d.read_object_property(504, "function_data", |d| {
                let catalog: ByteString = d.read_property(100, "catalog")?;
                let schema: ByteString = d.read_property(101, "schema")?;
                let table: ByteString = d.read_property(102, "table")?;
                let index_scan: bool = d.read_property(103, "is_index_scan")?;
                let create_index = d.read_property(104, "is_create_index")?;
                let result_ids: Vec<i64> = d.read_property_with_default(105, "result_ids")?;
                if index_scan || !result_ids.is_empty() {
                    return Err(Error::not_implemented("Binary index scan bind data"));
                }
                let name = d.read_property_with_explicit_default(
                    106,
                    "qualified_name",
                    QualifiedName::from_parts(catalog, &SchemaKey::new(schema), table),
                )?;
                Ok((name, create_index))
            })?;
            let found = ctx
                .get_entry(
                    name.catalog(),
                    &name.schema_key(),
                    CatalogType::Table,
                    name.name(),
                    true,
                )?
                .ok_or_else(|| Error::serialization("Serialized scan table not found"))?;
            if !matches!(&found.entry.kind, EntryKind::Table(entry) if entry.backend.is_none()) {
                return Err(Error::not_implemented("Binary scan of an external table"));
            }
            table = Some(found.entry);
            table_schema = Some((found.catalog, found.schema));
            is_create_index = create_index;
            TableFunction::new("seq_scan", Vec::new())
        } else {
            let found = call.entry(ctx, CatalogType::TableFunction)?;
            let EntryKind::TableFunction(functions) = &found.entry.kind else {
                return Err(Error::serialization("Expected a table function"));
            };
            parameters = d.read_property(206, "parameters")?;
            named_parameters = items(d, 207, "named_parameters", |d| {
                object(d, |d| {
                    Ok((
                        d.read_property::<ByteString>(0, "key")?,
                        d.read_property::<Value>(1, "value")?,
                    ))
                })
            })?;
            input_table_types = d.read_property(208, "input_table_types")?;
            input_table_names = d.read_property(209, "input_table_names")?;
            let positional = call.arguments.len() - call.names.len();
            FunctionBinder::new(ctx)
                .bind_table_function_overload(functions, &call.arguments[..positional])??
        };
        let projected_input = d.read_property(210, "projected_input")?;
        let mut column_ids: Vec<ColumnIndex> = d.read_property_with_default(211, "column_indexes")?;
        if !legacy_ids.is_empty() {
            if !column_ids.is_empty() {
                return Err(Error::serialization("Conflicting scan column lists"));
            }
            column_ids = legacy_ids.into_iter().map(ColumnIndex::new).collect();
        }
        let (file_filters, sample_options) = optional(d, 212, "extra_info", |d| {
            object(d, |d| {
                let filters = d.read_property_with_default(100, "file_filters")?;
                let total_files = d.read_property::<OptionalIdx>(101, "total_files")?.0;
                let filtered_files = d.read_property::<OptionalIdx>(102, "filtered_files")?.0;
                let sample_options = d.read_property_with_default(103, "sample_options")?;
                Ok((
                    FileFilterInfo {
                        filters,
                        total_files,
                        filtered_files,
                        expressions: optional(d, 104, "file_filter_expressions", |d| {
                            pointer(d, |d| super::list(d, |d| pointer(d, |d| self.expression(d))))
                        })?,
                    },
                    sample_options,
                ))
            })
        })?
        .unwrap_or_default();
        let ordinality_index = d
            .read_property_with_explicit_default(213, "ordinality_idx", OptionalIdx(None))?
            .0;
        let row_group_order = d.read_property_with_default(214, "row_group_order_options")?;
        let bind_data = if table.is_some() {
            None
        } else {
            let mut output = if let Some(output) = restored {
                output
            } else {
                let bind = function
                    .bind
                    .as_ref()
                    .ok_or_else(|| Error::serialization("Missing table function bind callback"))?;
                bind(&TableFunctionBindInput {
                    inputs: &parameters,
                    named_parameters: &named_parameters,
                    input_table_types: &input_table_types,
                    input_table_names: &input_table_names,
                    binder: Some(ctx),
                    bind_info: None,
                })?
            };
            if let Some(index) = ordinality_index {
                if index > output.return_types.len() as u64 {
                    return Err(Error::serialization("Invalid ordinality index"));
                }
                output.return_types.insert(index as usize, LogicalType::BIGINT);
            }
            if output.return_types != returned_types {
                return Err(Error::serialization("Schema changed while rebinding scan"));
            }
            output.bind_data
        };
        Ok(LogicalKind::Get(Box::new(LogicalGet {
            table_index,
            function,
            bind_data,
            process_local: false,
            returned_types,
            names,
            column_ids,
            projection_ids,
            parameters,
            named_parameters,
            input_table_types,
            input_table_names,
            projected_input,
            ordinality_index,
            shared_column_ids: None,
            scan_transaction: std::sync::Arc::downgrade(&ctx.transaction),
            table,
            table_schema,
            table_filters,
            dynamic_filters: None,
            sample_options,
            file_filters,
            row_group_order,
            is_create_index,
        })))
    }
}
