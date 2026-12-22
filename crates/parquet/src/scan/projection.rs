//! Turn the requested output paths into one physical read per root. A
//! projected field is extracted after schema mapping, before output filters.

use super::{ChildProjection, ColumnIndex, ColumnSource, ParquetBindData, TableFilter, child_projections};
use roastedduck_common::{Error, Result};
use roastedduck_function::cast::{CastParameters, cast_vector};
use roastedduck_types::variant::VariantPathComponent;
use roastedduck_types::{LogicalType, LogicalTypeId, Vector};

#[derive(Debug)]
pub(super) struct OutputMapping {
    pub sources: Vec<ColumnSource>,
    pub fields: Vec<OutputField>,
    pub filters: Vec<(usize, TableFilter)>,
}

#[derive(Debug)]
pub(super) struct OutputField {
    pub source: usize,
    steps: Vec<Step>,
    target: LogicalType,
}

#[derive(Debug)]
enum Step {
    Struct(usize),
    Variant(Vec<VariantPathComponent>),
}

impl OutputField {
    fn new(source: usize, column: &ColumnIndex) -> Result<Self> {
        let mut steps = Vec::new();
        let mut current = column;
        while current.is_pushdown_extract() {
            let [child] = current.child_indexes.as_slice() else {
                return Err(Error::internal("Parquet extract requires one child per level"));
            };
            if let Some(key) = &child.field {
                let component = VariantPathComponent::Key(key.clone());
                match steps.last_mut() {
                    Some(Step::Variant(path)) => path.push(component),
                    _ => steps.push(Step::Variant(vec![component])),
                }
            } else {
                steps.push(Step::Struct(child.index as usize));
            }
            current = child;
        }
        Ok(Self {
            source,
            steps,
            target: column.scan_type().clone(),
        })
    }

    fn read(&self, data: &ParquetBindData, roots: &[Vector], count: usize) -> Result<Vector> {
        let mut vector = roots[self.source].clone();
        for step in &self.steps {
            vector = match step {
                Step::Struct(index) => roastedduck_functions::scalar::struct_field(&vector, *index, count)?,
                Step::Variant(path) => roastedduck_types::variant_vector::extract(&vector, path, count)?,
            };
        }
        if !self.steps.is_empty() && vector.logical_type() != &self.target {
            vector = cast_vector(
                &data.casts,
                &vector,
                &self.target,
                count,
                &mut CastParameters::new(),
            )?;
        }
        Ok(vector)
    }
}

impl OutputMapping {
    pub fn direct_source(&self, position: usize) -> Option<&ColumnSource> {
        match self.fields.get(position) {
            Some(field) if !field.steps.is_empty() => None,
            Some(field) => self.sources.get(field.source),
            None => self.sources.get(position),
        }
    }

    /// The filter on the output column `position`, a field of a struct read as stored, as
    /// one on the read struct, with the struct's index in the reader. There it can skip row
    /// groups, like a filter on a whole column.
    pub fn struct_filter(&self, position: usize, filter: &TableFilter) -> Option<(usize, TableFilter)> {
        let field = self.fields.get(position)?;
        let ColumnSource::Reader {
            index,
            cast: None,
            target,
        } = self.sources.get(field.source)?
        else {
            return None;
        };
        // A typed VARIANT is read as a tree of structs that is not its type.
        if !matches!(target.id(), LogicalTypeId::Struct | LogicalTypeId::Tuple) {
            return None;
        }
        let mut ty = target;
        let mut path = Vec::with_capacity(field.steps.len());
        for step in &field.steps {
            let Step::Struct(child_index) = step else {
                return None;
            };
            let (name, child) = ty.struct_children()?.get(*child_index)?;
            path.push((*child_index, name));
            ty = child;
        }
        // The filter is on the values after a cast to the requested type.
        if ty != &field.target {
            return None;
        }
        let filter = path
            .into_iter()
            .rev()
            .fold(filter.clone(), |filter, (child_index, name)| {
                TableFilter::StructExtract {
                    child_index,
                    child_name: name.clone(),
                    child_filter: Box::new(filter),
                }
            });
        Some((*index, filter))
    }

    pub fn project(&self, data: &ParquetBindData, roots: Vec<Vector>, count: usize) -> Result<Vec<Vector>> {
        if self.fields.is_empty() {
            return Ok(roots);
        }
        self.fields
            .iter()
            .map(|field| field.read(data, &roots, count))
            .collect()
    }
}

/// Empty children means the entire value is needed at this level.
fn merge_fields(into: &mut Vec<ChildProjection>, fields: Vec<ChildProjection>) {
    if into.is_empty() || fields.is_empty() {
        into.clear();
        return;
    }
    for field in fields {
        if let Some(existing) = into.iter_mut().find(|child| child.index == field.index) {
            merge_fields(&mut existing.children, field.children);
        } else {
            into.push(field);
        }
    }
}

pub(super) struct ReadProjection {
    pub roots: Vec<u64>,
    pub children: Vec<Vec<ChildProjection>>,
    pub fields: Vec<OutputField>,
}

impl ReadProjection {
    pub fn new(ids: &[u64], columns: &[ColumnIndex]) -> Result<Self> {
        if !columns.iter().any(ColumnIndex::is_pushdown_extract) {
            return Ok(Self {
                roots: ids.to_vec(),
                children: columns.iter().map(child_projections).collect(),
                fields: Vec::new(),
            });
        }
        if ids.len() != columns.len() {
            return Err(Error::internal("Mismatched Parquet columns and extraction paths"));
        }
        let mut roots = Vec::new();
        let mut children = Vec::new();
        let mut fields = Vec::with_capacity(ids.len());
        let mut positions = std::collections::HashMap::new();
        for (&id, column) in ids.iter().zip(columns) {
            let requested = child_projections(column);
            let source = if let Some(&position) = positions.get(&id) {
                merge_fields(&mut children[position], requested);
                position
            } else {
                let position = roots.len();
                positions.insert(id, position);
                roots.push(id);
                children.push(requested);
                position
            };
            fields.push(OutputField::new(source, column)?);
        }
        Ok(Self {
            roots,
            children,
            fields,
        })
    }
}

/// Resolve a field path to the alternating field and `typed_value` indices in a
/// shredded Parquet object. Every ancestor and the leaf must be fully typed
/// across all row groups. Otherwise some rows could reside in the binary pool.
fn typed_path(
    mut stats: &roastedduck_storage::statistics::BaseStatistics,
    mut schema: &crate::schema::ColumnSchema,
    field: &OutputField,
) -> Option<Vec<usize>> {
    use roastedduck_storage::statistics::{find_child_stats, is_fully_shredded, typed_stats};
    let [Step::Variant(path)] = field.steps.as_slice() else {
        return None;
    };
    let mut indexes = Vec::with_capacity(path.len() * 2);
    for component in path {
        if !is_fully_shredded(stats) {
            return None;
        }
        stats = find_child_stats(stats, component)?;
        let VariantPathComponent::Key(key) = component else {
            return None;
        };
        if schema.logical_type.id() != LogicalTypeId::Struct {
            return None;
        }
        let (child_index, child) = schema
            .children
            .iter()
            .enumerate()
            .find(|(_, child)| &child.name == key)?;
        let (typed_index, typed) = child
            .children
            .iter()
            .enumerate()
            .find(|(_, child)| child.name == "typed_value")?;
        indexes.extend([child_index, typed_index]);
        schema = typed;
    }
    if !is_fully_shredded(stats)
        || schema.logical_type.is_nested()
        || typed_stats(stats).logical_type() != &schema.logical_type
    {
        return None;
    }
    // JSON conversion must see a VARIANT even when its physical value
    // is text. Ordinary supported casts can use a matching typed leaf.
    (field.target.id() == LogicalTypeId::Variant
        || field.target == schema.logical_type
        || roastedduck_types::variant::supports_typed_value(&field.target))
    .then_some(indexes)
}

impl OutputMapping {
    /// A root column may supply multiple fields. Only bypass its metadata
    /// and binary value when every request can use the typed tree.
    pub fn project_typed_variants(
        &mut self,
        reader: &super::ParquetReader,
        columns: &mut [super::ScanColumn],
        casts: &roastedduck_function::cast::CastFunctionSet,
    ) -> Result<()> {
        if self.fields.is_empty() {
            return Ok(());
        }
        for (root, source) in self.sources.iter().enumerate() {
            let ColumnSource::Reader {
                index,
                cast: None,
                target,
            } = source
            else {
                continue;
            };
            if target.id() != LogicalTypeId::Variant {
                continue;
            }
            let column = &mut columns[*index];
            let Some(schema) = column
                .file_index
                .and_then(|index| reader.root_schema.children.get(index))
            else {
                continue;
            };
            let Some(typed) = schema.children.get(2).filter(|child| child.name == "typed_value") else {
                continue;
            };
            let Some(stats) = reader.read_statistics(&schema.name, casts)? else {
                continue;
            };
            let Some(level) = stats.variant().and_then(|variant| variant.shredded_stats()) else {
                continue;
            };
            let paths = self
                .fields
                .iter()
                .enumerate()
                .filter(|(_, field)| field.source == root)
                .map(|(i, field)| typed_path(level, typed, field).map(|path| (i, path)))
                .collect::<Option<Vec<_>>>();
            let Some(paths) = paths else { continue };
            let mut selected = None;
            for (i, path) in paths {
                let mut next = Vec::new();
                for &index in path.iter().rev() {
                    next = vec![ChildProjection {
                        index,
                        children: next,
                    }];
                }
                if let Some(fields) = &mut selected {
                    merge_fields(fields, next);
                } else {
                    selected = Some(next);
                }
                self.fields[i].steps = path.into_iter().map(Step::Struct).collect();
            }
            if let Some(projection) = selected {
                column.children = projection;
                column.typed_variant = true;
            }
        }
        Ok(())
    }
}
