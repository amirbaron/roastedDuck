//! Leaf Bloom probes for predicates on one Parquet root column. A probe
//! proves absence only in the stored leaf's comparison domain.

use std::collections::HashMap;

use roastedduck_common::Result;
use roastedduck_planner::{Expression, ExpressionKind, ExpressionType};
use roastedduck_storage::TableFilter;
use roastedduck_types::compare::CompareOp;
use roastedduck_types::{LogicalTypeId, Value};

use super::{
    BloomFilter, ColumnSchema, ParquetReader, SchemaKind, bloom_excludes_constant, bloom_hash_strategy,
    normalized_interval_blooms,
};
use crate::metadata::read_bloom_filter;
use crate::thrift::RowGroup;

/// Extracts select from the values of a particular leaf. Arbitrary
/// functions, casts and other column references must not probe that leaf.
fn leaf<'a>(schema: &'a ColumnSchema, expr: &Expression) -> Option<&'a ColumnSchema> {
    use LogicalTypeId as L;
    let column = match &expr.kind {
        ExpressionKind::Reference(r) if r.index == 0 => schema,
        ExpressionKind::Function(call) => {
            let parent = leaf(schema, call.children.first()?)?;
            match (parent.logical_type.id(), &*call.function.name) {
                (L::Interval, b"normalized_interval") if call.children.len() == 1 => parent,
                (L::List, b"list_extract" | b"array_extract") => parent.children.first()?,
                (L::Map, b"map_extract_value") => parent.children.first()?.children.get(1)?,
                (L::Struct | L::Tuple, b"struct_extract" | b"struct_extract_at" | b"array_extract") => {
                    let field = call
                        .bind_info
                        .as_ref()?
                        .as_any()
                        .downcast_ref::<roastedduck_function::StructExtractBindData>()?;
                    parent.children.get(field.0)?
                }
                _ => return None,
            }
        }
        _ => return None,
    };
    (column.logical_type == expr.return_type).then_some(column)
}

pub(super) struct Probes<'a> {
    reader: &'a ParquetReader,
    group: &'a RowGroup,
    normalized_intervals: bool,
    filters: HashMap<usize, Option<BloomFilter>>,
}

impl<'a> Probes<'a> {
    pub fn new(reader: &'a ParquetReader, group: &'a RowGroup) -> Self {
        Self {
            reader,
            group,
            normalized_intervals: normalized_interval_blooms(reader.metadata()),
            filters: HashMap::new(),
        }
    }

    fn absent(&mut self, schema: &ColumnSchema, value: &Value) -> Result<bool> {
        if schema.kind != SchemaKind::Column
            || !schema.children.is_empty()
            || value.is_null()
            || value.logical_type() != &schema.logical_type
            || (self.reader.options.utf8_validation != crate::schema::Utf8Validation::Strict
                && schema.logical_type.id() == LogicalTypeId::Varchar)
        {
            return Ok(false);
        }
        let Some(strategy) = bloom_hash_strategy(schema, self.normalized_intervals) else {
            return Ok(false);
        };
        let index = schema.column_index;
        let Some(meta) = self.group.columns.get(index).and_then(|c| c.meta_data.as_ref()) else {
            return Ok(false);
        };
        let bloom = match self.filters.entry(index) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(read_bloom_filter(self.reader, meta)?)
            }
        };
        Ok(bloom
            .as_ref()
            .is_some_and(|bloom| bloom_excludes_constant(value, bloom, schema, strategy)))
    }

    fn expression(&mut self, schema: &ColumnSchema, expr: &Expression) -> Result<bool> {
        use ExpressionType as E;
        match &expr.kind {
            ExpressionKind::Comparison(cmp)
                if matches!(expr.expression_type, E::CompareEqual | E::CompareNotDistinctFrom) =>
            {
                let (input, value) = if let Some(value) = cmp.right.as_constant() {
                    (&cmp.left, value)
                } else if let Some(value) = cmp.left.as_constant() {
                    (&cmp.right, value)
                } else {
                    return Ok(false);
                };
                let Some(column) = leaf(schema, input) else {
                    return Ok(false);
                };
                self.absent(column, value)
            }
            ExpressionKind::Operator(op) if expr.expression_type == E::CompareIn => {
                let Some((input, candidates)) = op.children.split_first() else {
                    return Ok(false);
                };
                let Some(column) = leaf(schema, input) else {
                    return Ok(false);
                };
                for candidate in candidates {
                    let Some(value) = candidate.as_constant() else {
                        return Ok(false);
                    };
                    if !value.is_null() && !self.absent(column, value)? {
                        return Ok(false);
                    }
                }
                Ok(!candidates.is_empty())
            }
            ExpressionKind::Conjunction(conjunction) => {
                let and = expr.expression_type == E::ConjunctionAnd;
                for child in &conjunction.children {
                    if self.expression(schema, child)? == and {
                        return Ok(and);
                    }
                }
                Ok(!and)
            }
            _ => Ok(false),
        }
    }

    pub fn excludes(&mut self, schema: &ColumnSchema, filter: &TableFilter) -> Result<bool> {
        match filter {
            TableFilter::ConstantComparison {
                op: CompareOp::Equal,
                constant,
            } => self.absent(schema, constant),
            TableFilter::In(values) => {
                for value in values {
                    if !value.is_null() && !self.absent(schema, value)? {
                        return Ok(false);
                    }
                }
                Ok(!values.is_empty())
            }
            TableFilter::Expression(predicate) => {
                let Some(expr) = predicate
                    .bound_predicate()
                    .and_then(|e| e.downcast_ref::<Expression>())
                else {
                    return Ok(false);
                };
                self.expression(schema, expr)
            }
            TableFilter::StructExtract {
                child_index,
                child_filter,
                ..
            } => {
                let Some(child) = schema.children.get(*child_index) else {
                    return Ok(false);
                };
                self.excludes(child, child_filter)
            }
            TableFilter::Optional(Some(child)) => self.excludes(schema, child),
            TableFilter::SelectivityOptional(filter) => self.excludes(schema, &filter.child),
            TableFilter::And(children) | TableFilter::Or(children) => {
                // One impossible conjunct suffices. Every disjunct must be impossible.
                let and = matches!(filter, TableFilter::And(_));
                for child in children {
                    if self.excludes(schema, child)? == and {
                        return Ok(and);
                    }
                }
                Ok(!and)
            }
            _ => Ok(false),
        }
    }
}
