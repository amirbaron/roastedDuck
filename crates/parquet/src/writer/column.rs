//! Column writers (DuckDB's `ColumnWriter`, `PrimitiveColumnWriter`, `ListColumnWriter`,
//! `ArrayColumnWriter` and `StructColumnWriter`): definition and repetition levels, page
//! splitting, page encoding and compression, and the column chunk metadata.
//!
//! A row group is written in DuckDB's phases: `analyze` (dictionary candidates),
//! `prepare` (levels and page boundaries), `begin_write`, `write` (encode pages) and
//! `finalize_write` (write pages to the file).

use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_types::{ListEntry, LogicalType, LogicalTypeId, SelectionVector, Vector};

use super::encoders::RleBpEncoder;
use super::stats::WriterStatistics;
use super::values::ValueWriter;
use super::{FileSink, WriterOptions};
use crate::compression::compress;
use crate::decode::compute_bit_width;
use crate::thrift::{
    BoundaryOrder, ColumnChunk, ColumnIndex, ColumnMetaData, ConvertedType, DataPageHeader, DictionaryPageHeader,
    Encoding, FieldRepetitionType, OffsetIndex, PageHeader, PageLocation, PageType, SchemaElement, Type,
};

/// A definition level of a value that is defined at every level (`PARQUET_DEFINE_VALID`).
pub const DEFINE_VALID: u16 = u16::MAX;


/// The schema of a column being written (the writer's `ParquetColumnSchema`).
#[derive(Clone, Debug)]
pub struct WriterSchema {
    pub name: roastedduck_common::ByteString,
    pub logical_type: LogicalType,
    pub max_define: u16,
    pub max_repeat: u16,
    pub repetition: FieldRepetitionType,
    pub field_id: Option<i32>,
    /// `path_in_schema` of the column chunks below this node.
    pub path: Vec<roastedduck_common::ByteString>,
}

/// The levels computed for a node while preparing a row group (`ColumnWriterState`).
#[derive(Debug, Default)]
pub struct Levels {
    pub definition: Vec<u16>,
    pub repetition: Vec<u16>,
    /// Entries that hold no value of this node (NULL or empty parents, empty lists).
    pub is_empty: Vec<u8>,
    pub parent_null_count: u64,
    pub null_count: u64,
}

/// A node of the writer tree.
#[derive(Debug)]
pub enum ColumnWriter {
    Primitive(Box<PrimitiveWriter>),
    /// LIST, MAP (over a REPEATED key/value struct) and ARRAY.
    List(Box<ListWriter>),
    Struct(StructWriter),
    /// VARIANT (`VariantColumnWriter`): a struct of `metadata`, `value` and an optional
    /// shredded `typed_value`, written from the transformed values.
    Variant(Box<VariantWriter>),
}

/// The writer of a VARIANT column (`VariantColumnWriter`).
#[derive(Debug)]
pub struct VariantWriter {
    /// The VARIANT group.
    pub schema: WriterSchema,
    /// The struct of `metadata`, `value` and `typed_value` (`TransformedType`).
    pub inner: ColumnWriter,
    /// The type the values are shredded on, if any.
    pub shredding: Option<LogicalType>,
    /// Whether the column was analyzed for shredding already (`is_analyzed`).
    pub analyzed: bool,
}

impl VariantWriter {
    /// The type of the transformed values: the inner struct's.
    pub fn transformed_type(&self) -> &LogicalType {
        &self.inner.schema().logical_type
    }

    /// The number of children of the inner struct.
    pub fn child_count(&self) -> usize {
        match &self.inner {
            ColumnWriter::Struct(node) => node.children.len(),
            _ => 0,
        }
    }
}

/// `ColumnWriter::DecrementMaxDefineRecursive`.
fn decrement_max_define(writer: &mut ColumnWriter) {
    match writer {
        ColumnWriter::Primitive(node) => node.schema.max_define -= 1,
        ColumnWriter::List(node) => {
            node.schema.max_define -= 1;
            decrement_max_define(&mut node.child);
        }
        ColumnWriter::Struct(node) => {
            node.schema.max_define -= 1;
            node.children.iter_mut().for_each(decrement_max_define);
        }
        ColumnWriter::Variant(node) => {
            node.schema.max_define -= 1;
            decrement_max_define(&mut node.inner);
        }
    }
}

/// `MarkRepetitionRequired`.
fn mark_required(writer: &mut ColumnWriter) {
    let schema = match writer {
        ColumnWriter::Primitive(node) => &mut node.schema,
        ColumnWriter::List(node) => &mut node.schema,
        ColumnWriter::Struct(node) => &mut node.schema,
        ColumnWriter::Variant(node) => &mut node.schema,
    };
    if schema.repetition == FieldRepetitionType::REQUIRED {
        return;
    }
    schema.repetition = FieldRepetitionType::REQUIRED;
    decrement_max_define(writer);
}

/// `MarkShreddedGroupRequired`: field and element groups below `typed_value` are
/// REQUIRED, recursively.
fn mark_shredded_group_required(group: &mut ColumnWriter) {
    mark_required(group);
    if let ColumnWriter::Struct(node) = group
        && let Some(typed_value) = node
            .children
            .iter_mut()
            .find(|child| child.schema().name == "typed_value")
    {
        mark_typed_value_groups_required(typed_value);
    }
}

/// `MarkTypedValueShreddingGroupsRequired`.
fn mark_typed_value_groups_required(typed_value: &mut ColumnWriter) {
    match typed_value {
        ColumnWriter::Struct(node) => node.children.iter_mut().for_each(mark_shredded_group_required),
        ColumnWriter::List(node) => mark_shredded_group_required(&mut node.child),
        _ => {}
    }
}

fn map_key_null_error() -> Error {
    Error::new(
        ErrorKind::Io,
        "Parquet writer: map key column is not allowed to contain NULL values",
    )
}

/// `ColumnWriter::HandleRepeatLevels`.
fn handle_repeat_levels(levels: &mut Levels, parent: Option<&Levels>) {
    let Some(parent) = parent else {
        return;
    };
    if levels.repetition.len() >= parent.repetition.len() {
        return;
    }
    let start = levels.repetition.len();
    levels.repetition.extend_from_slice(&parent.repetition[start..]);
}

/// `ColumnWriter::HandleDefineLevels`.
fn handle_define_levels(
    levels: &mut Levels,
    parent: Option<&Levels>,
    vector: &Vector,
    count: usize,
    define_value: u16,
    null_value: u16,
    can_have_nulls: bool,
) -> Result<()> {
    let validity = vector.validity();
    if let Some(parent) = parent {
        let start = levels.definition.len();
        let parents = parent.definition.get(start..).unwrap_or_default();
        levels.definition.reserve(parents.len());
        if validity.is_all_valid() {
            levels.definition.extend(parents.iter().map(|&level| {
                if level == DEFINE_VALID {
                    define_value
                } else {
                    level
                }
            }));
            levels.parent_null_count +=
                parents.iter().filter(|&&level| level != DEFINE_VALID).count() as u64;
            return Ok(());
        }
        let is_empty = parent.is_empty.get(start..).unwrap_or_default();
        let mut vector_index = 0;
        for (index, &level) in parents.iter().enumerate() {
            levels.definition.push(if level != DEFINE_VALID {
                levels.parent_null_count += 1;
                level
            } else if validity.is_valid(vector_index) {
                define_value
            } else {
                if !can_have_nulls {
                    return Err(map_key_null_error());
                }
                levels.null_count += 1;
                null_value
            });
            vector_index += usize::from(is_empty.get(index).is_none_or(|&is_empty| is_empty == 0));
        }
        return Ok(());
    }
    if validity.is_all_valid() {
        levels.definition.extend(std::iter::repeat_n(define_value, count));
    } else {
        for row in 0..count {
            let is_null = !validity.is_valid(row);
            levels
                .definition
                .push(if is_null { null_value } else { define_value });
            levels.null_count += u64::from(is_null);
        }
    }
    if !can_have_nulls && levels.null_count != 0 {
        return Err(map_key_null_error());
    }
    Ok(())
}

impl ColumnWriter {
    /// `ColumnWriter::HasTransform`: whether the column's values are transformed before
    /// they are written (VARIANT); a transformed column below another one is not supported.
    pub fn has_transform(&self) -> Result<bool> {
        let children: &[ColumnWriter] = match self {
            Self::Variant(_) => return Ok(true),
            Self::Primitive(_) => return Ok(false),
            Self::List(writer) => std::slice::from_ref(&writer.child),
            Self::Struct(writer) => &writer.children,
        };
        for child in children {
            if child.has_transform()? {
                return Err(Error::not_implemented(format!(
                    "ColumnWriter of type '{}' requires a transform, but is not a root column, this isn't \
                     supported currently",
                    child.schema().logical_type
                )));
            }
        }
        Ok(false)
    }

    pub fn schema(&self) -> &WriterSchema {
        match self {
            Self::Primitive(writer) => &writer.schema,
            Self::List(writer) => &writer.schema,
            Self::Struct(writer) => &writer.schema,
            Self::Variant(writer) => &writer.schema,
        }
    }

    /// `FinalizeSchema`: appends the schema elements; returns the number of leaves.
    pub fn finalize_schema(
        &mut self,
        schemas: &mut Vec<SchemaElement>,
        options: &WriterOptions,
    ) -> Result<usize> {
        match self {
            Self::Primitive(writer) => {
                let schema = &writer.schema;
                let mut element = SchemaElement {
                    type_: Some(writer.values.parquet_type()),
                    repetition_type: Some(schema.repetition),
                    name: schema.name.clone(),
                    field_id: schema.field_id,
                    ..SchemaElement::default()
                };
                set_schema_properties(&schema.logical_type, &mut element, options);
                schemas.push(element);
                Ok(1)
            }
            Self::List(writer) => {
                writer.schema_index = schemas.len();
                let schema = &writer.schema;
                let is_map = schema.logical_type.id() == LogicalTypeId::Map;
                schemas.push(SchemaElement {
                    repetition_type: Some(schema.repetition),
                    num_children: Some(1),
                    converted_type: Some(if is_map {
                        ConvertedType::MAP
                    } else {
                        ConvertedType::LIST
                    }),
                    name: schema.name.clone(),
                    field_id: schema.field_id,
                    ..SchemaElement::default()
                });
                if !is_map {
                    schemas.push(SchemaElement {
                        repetition_type: Some(FieldRepetitionType::REPEATED),
                        num_children: Some(1),
                        name: "list".to_owned().into(),
                        ..SchemaElement::default()
                    });
                }
                writer.child.finalize_schema(schemas, options)
            }
            Self::Struct(writer) => {
                writer.schema_index = schemas.len();
                let schema = &writer.schema;
                schemas.push(SchemaElement {
                    repetition_type: Some(schema.repetition),
                    num_children: Some(writer.children.len() as i32),
                    name: schema.name.clone(),
                    field_id: schema.field_id,
                    ..SchemaElement::default()
                });
                let mut leaves = 0;
                for child in &mut writer.children {
                    leaves += child.finalize_schema(schemas, options)?;
                }
                Ok(leaves)
            }
            Self::Variant(writer) => {
                // `VariantColumnWriter::FinalizeSchema`.
                let ColumnWriter::Struct(inner) = &mut writer.inner else {
                    return Err(Error::internal("VARIANT writer without its struct"));
                };
                // The transformed struct occupies the VARIANT group's schema
                // slot. Its children follow it just as for an ordinary STRUCT.
                inner.schema_index = schemas.len();
                if let Some(typed_value) = inner
                    .children
                    .iter_mut()
                    .find(|child| child.schema().name == "typed_value")
                {
                    mark_typed_value_groups_required(typed_value);
                }
                let schema = &writer.schema;
                schemas.push(SchemaElement {
                    repetition_type: Some(schema.repetition),
                    num_children: Some(inner.children.len() as i32),
                    name: schema.name.clone(),
                    field_id: schema.field_id,
                    logical_type: Some(crate::thrift::LogicalType {
                        variant: Some(crate::thrift::VariantType {
                            specification_version: Some(1),
                        }),
                        ..crate::thrift::LogicalType::default()
                    }),
                    ..SchemaElement::default()
                });
                let mut leaves = 0;
                for child in &mut inner.children {
                    leaves += child.finalize_schema(schemas, options)?;
                }
                Ok(leaves)
            }
        }
    }

    /// `InitializeWriteState`: starts a row group; registers the column chunks.
    pub fn initialize_write(
        &mut self,
        columns: &mut Vec<ColumnChunk>,
        num_rows: usize,
        options: &WriterOptions,
    ) {
        match self {
            Self::Primitive(writer) => writer.initialize_write(columns, num_rows, options),
            Self::List(writer) => {
                writer.levels = Levels::default();
                writer.parent_index = 0;
                writer.own_null_count = 0;
                writer.num_values = 0;
                writer.child.initialize_write(columns, num_rows, options);
            }
            Self::Struct(writer) => {
                writer.levels = Levels::default();
                writer.own_null_count = 0;
                for child in &mut writer.children {
                    child.initialize_write(columns, num_rows, options);
                }
            }
            Self::Variant(writer) => writer.inner.initialize_write(columns, num_rows, options),
        }
    }

    /// `HasAnalyze`.
    pub fn has_analyze(&self) -> bool {
        match self {
            Self::Primitive(writer) => writer.values.has_analyze(),
            Self::List(writer) => writer.child.has_analyze(),
            Self::Struct(writer) => writer.children.iter().any(ColumnWriter::has_analyze),
            Self::Variant(writer) => writer.inner.has_analyze(),
        }
    }

    /// `Analyze`.
    pub fn analyze(&mut self, parent: Option<&Levels>, vector: &Vector, count: usize) -> Result<()> {
        match self {
            Self::Primitive(writer) => {
                let levels_len = writer.levels.definition.len();
                writer.values.analyze(vector, parent, levels_len, count)
            }
            Self::List(writer) => {
                if writer.is_array {
                    let size = array_size(vector);
                    let child = vector
                        .array_child()
                        .ok_or_else(|| Error::internal("ARRAY vector without a child"))?;
                    writer.child.analyze(Some(&writer.levels), child, size * count)
                } else {
                    let (child, size) = vector
                        .list_child()
                        .ok_or_else(|| Error::internal("LIST vector without a child"))?;
                    writer.child.analyze(Some(&writer.levels), child, size)
                }
            }
            Self::Struct(writer) => {
                let children = vector
                    .struct_children()
                    .ok_or_else(|| Error::internal("STRUCT vector without children"))?;
                for (child_writer, child) in writer.children.iter_mut().zip(children) {
                    if child_writer.has_analyze() {
                        child_writer.analyze(Some(&writer.levels), child, count)?;
                    }
                }
                Ok(())
            }
            Self::Variant(writer) => writer.inner.analyze(parent, vector, count),
        }
    }

    /// `FinalizeAnalyze`.
    pub fn finalize_analyze(&mut self, options: &WriterOptions) {
        match self {
            Self::Primitive(writer) => writer.values.finalize_analyze(options),
            Self::List(writer) => writer.child.finalize_analyze(options),
            Self::Struct(writer) => {
                for child in &mut writer.children {
                    if child.has_analyze() {
                        child.finalize_analyze(options);
                    }
                }
            }
            Self::Variant(writer) => writer.inner.finalize_analyze(options),
        }
    }

    /// `Prepare`: computes the levels and page boundaries of a chunk.
    pub fn prepare(
        &mut self,
        parent: Option<&Levels>,
        vector: &Vector,
        count: usize,
        can_span_pages: bool,
    ) -> Result<()> {
        match self {
            Self::Primitive(writer) => writer.prepare(parent, vector, count, can_span_pages),
            Self::List(writer) => writer.prepare(parent, vector, count),
            Self::Struct(writer) => {
                let levels = &mut writer.levels;
                if let Some(parent) = parent
                    && levels.is_empty.len() < parent.is_empty.len()
                {
                    let start = levels.is_empty.len();
                    levels.is_empty.extend_from_slice(&parent.is_empty[start..]);
                }
                handle_repeat_levels(levels, parent);
                handle_define_levels(
                    levels,
                    parent,
                    vector,
                    count,
                    DEFINE_VALID,
                    writer.schema.max_define - 1,
                    writer.schema.repetition == FieldRepetitionType::OPTIONAL,
                )?;
                writer.own_null_count = writer.levels.null_count;
                let children = vector
                    .struct_children()
                    .ok_or_else(|| Error::internal("STRUCT vector without children"))?;
                for (child_writer, child) in writer.children.iter_mut().zip(children) {
                    child_writer.prepare(Some(&writer.levels), child, count, can_span_pages)?;
                }
                Ok(())
            }
            Self::Variant(writer) => writer.inner.prepare(parent, vector, count, can_span_pages),
        }
    }

    /// `BeginWrite`.
    pub fn begin_write(&mut self, options: &WriterOptions) -> Result<()> {
        match self {
            Self::Primitive(writer) => writer.begin_write(options),
            Self::List(writer) => writer.child.begin_write(options),
            Self::Struct(writer) => {
                for child in &mut writer.children {
                    child.begin_write(options)?;
                }
                Ok(())
            }
            Self::Variant(writer) => writer.inner.begin_write(options),
        }
    }

    /// `Write`: encodes the values of a chunk into pages.
    pub fn write(&mut self, vector: &Vector, count: usize, options: &WriterOptions) -> Result<()> {
        match self {
            Self::Primitive(writer) => writer.write(vector, count, options),
            Self::List(writer) => {
                if writer.is_array {
                    let size = array_size(vector);
                    let child = vector
                        .array_child()
                        .ok_or_else(|| Error::internal("ARRAY vector without a child"))?;
                    writer.child.write(child, count * size, options)
                } else {
                    let (child, length) = consecutive_child_list(vector, count)?;
                    writer.child.write(&child, length, options)
                }
            }
            Self::Struct(writer) => {
                let children = vector
                    .struct_children()
                    .ok_or_else(|| Error::internal("STRUCT vector without children"))?;
                for (child_writer, child) in writer.children.iter_mut().zip(children) {
                    child_writer.write(child, count, options)?;
                }
                Ok(())
            }
            Self::Variant(writer) => writer.inner.write(vector, count, options),
        }
    }

    /// `FinalizeWrite`: writes the pages and completes the column chunks; the LIST and STRUCT
    /// columns report their NULLs and values (`FlushNestedColumnStats`).
    pub fn finalize_write(
        &mut self,
        columns: &mut [ColumnChunk],
        total_byte_size: &mut i64,
        sink: &mut FileSink,
        options: &WriterOptions,
        output: &mut Vec<FinishedColumn>,
        nested: &mut Vec<NestedStats>,
    ) -> Result<()> {
        match self {
            Self::Primitive(writer) => writer.finalize_write(columns, total_byte_size, sink, options, output),
            Self::List(writer) => {
                nested.push(NestedStats {
                    schema_index: writer.schema_index,
                    null_count: writer.own_null_count,
                    num_values: writer.num_values,
                });
                writer
                    .child
                    .finalize_write(columns, total_byte_size, sink, options, output, nested)
            }
            Self::Struct(writer) => {
                nested.push(NestedStats {
                    schema_index: writer.schema_index,
                    null_count: writer.own_null_count,
                    num_values: (writer.levels.definition.len() as u64).saturating_sub(writer.levels.parent_null_count),
                });
                for child in &mut writer.children {
                    child.finalize_write(columns, total_byte_size, sink, options, output, nested)?;
                }
                Ok(())
            }
            Self::Variant(writer) => writer
                .inner
                .finalize_write(columns, total_byte_size, sink, options, output, nested),
        }
    }
}

fn array_size(vector: &Vector) -> usize {
    vector
        .logical_type()
        .array_child()
        .map_or(0, |(_, size)| size as usize)
}

/// `GetConsecutiveChildList`: the child rows of the valid lists, in order.
fn consecutive_child_list(vector: &Vector, count: usize) -> Result<(Vector, usize)> {
    let (child, _) = vector
        .list_child()
        .ok_or_else(|| Error::internal("LIST vector without a child"))?;
    let entries = vector.values::<ListEntry>();
    let validity = vector.validity();
    let mut consecutive = true;
    let mut total = 0u64;
    for (row, entry) in entries.iter().enumerate().take(count) {
        if !validity.is_valid(row) {
            continue;
        }
        if entry.offset != total {
            consecutive = false;
        }
        total += entry.length;
    }
    if consecutive {
        return Ok((child.clone(), total as usize));
    }
    let mut sel = Vec::with_capacity(total as usize);
    for (row, entry) in entries.iter().enumerate().take(count) {
        if !validity.is_valid(row) {
            continue;
        }
        sel.extend(entry.range().map(|index| index as u32));
    }
    let sliced = child.slice(&SelectionVector::new(sel));
    let mut flat = Vector::flat(child.logical_type().clone(), total as usize);
    roastedduck_types::vector_ops::copy_rows(&sliced, 0, total as usize, &mut flat, 0)?;
    Ok((flat, total as usize))
}

/// The writer of a LIST/MAP/ARRAY column (`ListColumnWriter` / `ArrayColumnWriter`).
#[derive(Debug)]
pub struct ListWriter {
    pub schema: WriterSchema,
    pub child: ColumnWriter,
    pub is_array: bool,
    levels: Levels,
    parent_index: usize,
    /// The index of the column's schema element (`SchemaIndex`).
    pub schema_index: usize,
    /// The NULL lists and the lists of the row group (`own_null_count`, `num_values`).
    own_null_count: u64,
    num_values: u64,
}

impl ListWriter {
    pub fn new(schema: WriterSchema, child: ColumnWriter, is_array: bool) -> Self {
        Self {
            schema,
            child,
            is_array,
            levels: Levels::default(),
            parent_index: 0,
            schema_index: 0,
            own_null_count: 0,
            num_values: 0,
        }
    }

    fn can_have_nulls(&self) -> bool {
        self.schema.repetition == FieldRepetitionType::OPTIONAL
    }

    /// `ArrayColumnWriter::WriteArrayState`.
    fn push_array(&mut self, size: usize, first_repeat: u16, define: u16, is_empty: bool) {
        let levels = &mut self.levels;
        levels.definition.push(define);
        levels.repetition.push(first_repeat);
        levels.is_empty.push(u8::from(is_empty));
        if is_empty {
            return;
        }
        for _ in 1..size {
            levels.repetition.push(self.schema.max_repeat + 1);
            levels.definition.push(define);
            levels.is_empty.push(0);
        }
    }

    fn prepare(&mut self, parent: Option<&Levels>, vector: &Vector, count: usize) -> Result<()> {
        let vcount = parent.map_or(count, |parent| parent.definition.len() - self.parent_index);
        let validity = vector.validity().clone();
        let max_repeat = self.schema.max_repeat;
        let max_define = self.schema.max_define;
        let mut vector_index = 0;
        let size = if self.is_array { array_size(vector) } else { 0 };
        let entries: Vec<ListEntry> = if self.is_array {
            Vec::new()
        } else {
            vector.values::<ListEntry>().to_vec()
        };
        for i in 0..vcount {
            let parent_index = self.parent_index + i;
            if let Some(parent) = parent
                && !parent.is_empty.is_empty()
                && parent.is_empty[parent_index] != 0
            {
                if self.is_array {
                    self.push_array(
                        size,
                        parent.repetition[parent_index],
                        parent.definition[parent_index],
                        true,
                    );
                } else {
                    self.levels.definition.push(parent.definition[parent_index]);
                    self.levels.repetition.push(parent.repetition[parent_index]);
                    self.levels.is_empty.push(1);
                }
                continue;
            }
            let first_repeat = match parent {
                Some(parent) if !parent.repetition.is_empty() => parent.repetition[parent_index],
                _ => max_repeat,
            };
            if let Some(parent) = parent
                && parent.definition[parent_index] != DEFINE_VALID
            {
                if self.is_array {
                    self.push_array(size, first_repeat, parent.definition[parent_index], false);
                } else {
                    self.levels.definition.push(parent.definition[parent_index]);
                    self.levels.repetition.push(first_repeat);
                    self.levels.is_empty.push(1);
                }
            } else if validity.is_valid(vector_index) {
                self.num_values += 1;
                if self.is_array {
                    self.push_array(size, first_repeat, DEFINE_VALID, false);
                } else {
                    let length = entries[vector_index].length;
                    if length == 0 {
                        self.levels.definition.push(max_define);
                        self.levels.is_empty.push(1);
                    } else {
                        self.levels.definition.push(DEFINE_VALID);
                        self.levels.is_empty.push(0);
                    }
                    self.levels.repetition.push(first_repeat);
                    for _ in 1..length {
                        self.levels.repetition.push(max_repeat + 1);
                        self.levels.definition.push(DEFINE_VALID);
                        self.levels.is_empty.push(0);
                    }
                }
            } else if self.is_array {
                self.own_null_count += 1;
                self.num_values += 1;
                self.push_array(size, first_repeat, max_define - 1, false);
            } else {
                if !self.can_have_nulls() {
                    return Err(map_key_null_error());
                }
                self.own_null_count += 1;
                self.num_values += 1;
                self.levels.definition.push(max_define - 1);
                self.levels.repetition.push(first_repeat);
                self.levels.is_empty.push(1);
            }
            vector_index += 1;
        }
        self.parent_index += vcount;
        if self.is_array {
            let child = vector
                .array_child()
                .ok_or_else(|| Error::internal("ARRAY vector without a child"))?;
            self.child.prepare(Some(&self.levels), child, count * size, false)
        } else {
            let (child, length) = consecutive_child_list(vector, count)?;
            self.child.prepare(Some(&self.levels), &child, length, false)
        }
    }
}

/// The writer of a STRUCT column (`StructColumnWriter`).
#[derive(Debug)]
pub struct StructWriter {
    pub schema: WriterSchema,
    pub children: Vec<ColumnWriter>,
    levels: Levels,
    /// The index of the column's schema element (`SchemaIndex`).
    pub schema_index: usize,
    /// The NULL structs of the row group before ancestors' NULLs are added (`own_null_count`).
    own_null_count: u64,
}

impl StructWriter {
    pub fn new(schema: WriterSchema, children: Vec<ColumnWriter>) -> Self {
        Self {
            schema,
            children,
            levels: Levels::default(),
            schema_index: 0,
            own_null_count: 0,
        }
    }
}

/// `PageInformation`.
#[derive(Clone, Debug, Default)]
struct PageInformation {
    offset: usize,
    row_count: usize,
    empty_count: usize,
    estimated_page_size: usize,
    null_count: usize,
}

/// `PageWriteInformation`.
struct PageWrite {
    header: PageHeader,
    /// The uncompressed page while it is written.
    buffer: Vec<u8>,
    /// The compressed page.
    compressed: Vec<u8>,
    write_count: usize,
    max_write_count: usize,
    /// With the page index: the rows the page holds (`num_rows`), its NULLs (`null_count`)
    /// and its statistics (`page_stats`).
    num_rows: usize,
    null_count: usize,
    page_stats: Option<Box<dyn WriterStatistics>>,
}

impl std::fmt::Debug for PageWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageWrite")
            .field("header", &self.header)
            .field("num_rows", &self.num_rows)
            .finish_non_exhaustive()
    }
}

/// The page index of a column chunk (`ParquetPageIndexEntry`): written in front of the footer.
#[derive(Debug, Clone, Default)]
pub struct PageIndexEntry {
    pub column_index: ColumnIndex,
    pub offset_index: OffsetIndex,
    /// Whether the `ColumnIndex` is written (pages without statistics or with NaN values rule it
    /// out; the `OffsetIndex` is written regardless).
    pub has_column_index: bool,
}

/// A written column chunk with what `RETURN_STATS` reports about it.
#[derive(Debug, Clone)]
pub struct FinishedColumn {
    pub column_index: usize,
    pub has_nan: bool,
    pub can_have_nan: bool,
    pub nan_count: u64,
    /// The min/max of the values when NaNs kept them out of the file, and their exactness.
    pub nan_min_max: Option<(Vec<u8>, Vec<u8>, bool, bool)>,
    /// The geometry statistics of a GEOMETRY column: its name, type and statistics.
    pub geo: Option<(roastedduck_common::ByteString, LogicalType, crate::geo::GeoStats)>,
    pub bloom_filter: Option<super::bloom::BloomFilter>,
    pub page_index: Option<PageIndexEntry>,
}

/// The NULLs and values of a LIST or STRUCT column for `RETURN_STATS` (`FlushNestedColumnStats`),
/// by schema index.
#[derive(Debug, Clone, Copy)]
pub struct NestedStats {
    pub schema_index: usize,
    pub null_count: u64,
    pub num_values: u64,
}

/// The writer of a leaf column (`PrimitiveColumnWriter`).
#[derive(Debug)]
pub struct PrimitiveWriter {
    pub schema: WriterSchema,
    pub values: Box<dyn ValueWriter>,
    levels: Levels,
    column_index: usize,
    num_values: i64,
    page_info: Vec<PageInformation>,
    pages: Vec<PageWrite>,
    current_page: usize,
    /// `DataPageSizeLimit` and `WritePageIndex` of the row group being written.
    page_size_limit: usize,
    write_page_index: bool,
    /// Whether every page begins at a row boundary, as the `OffsetIndex` requires
    /// (`pages_start_at_rows`).
    pages_start_at_rows: bool,
    /// With the page index: the statistics of the column chunk, merged from its pages.
    chunk_stats: Option<Box<dyn WriterStatistics>>,
    /// Page buffers of earlier row groups, reused so each row group does not allocate
    /// (and fragment) its large buffers anew.
    spare_buffers: Vec<Vec<u8>>,
}

impl PrimitiveWriter {
    /// An empty buffer with room for `capacity` bytes, reusing a spare one.
    fn take_buffer(&mut self, capacity: usize) -> Vec<u8> {
        let mut buffer = self.spare_buffers.pop().unwrap_or_default();
        buffer.clear();
        buffer.reserve(capacity);
        buffer
    }

    /// Keeps `buffer` for later pages.
    fn recycle_buffer(&mut self, buffer: Vec<u8>) {
        if buffer.capacity() > 0 {
            self.spare_buffers.push(buffer);
        }
    }

    pub fn new(schema: WriterSchema, values: Box<dyn ValueWriter>) -> Self {
        Self {
            schema,
            values,
            levels: Levels::default(),
            column_index: 0,
            num_values: 0,
            page_info: Vec::new(),
            pages: Vec::new(),
            current_page: 0,
            page_size_limit: super::MAX_UNCOMPRESSED_PAGE_SIZE,
            write_page_index: false,
            pages_start_at_rows: true,
            chunk_stats: None,
            spare_buffers: Vec::new(),
        }
    }

    fn can_have_nulls(&self) -> bool {
        self.schema.repetition == FieldRepetitionType::OPTIONAL
    }

    /// `InitializeWriteState` + `RegisterToRowGroup`.
    fn initialize_write(&mut self, columns: &mut Vec<ColumnChunk>, num_rows: usize, options: &WriterOptions) {
        self.levels = Levels::default();
        self.column_index = columns.len();
        self.num_values = 0;
        self.page_info = vec![PageInformation::default()];
        self.pages.clear();
        self.current_page = 0;
        self.page_size_limit = options.data_page_size_limit;
        self.write_page_index = options.write_page_index;
        self.pages_start_at_rows = true;
        self.chunk_stats = None;
        self.values.begin_row_group(num_rows, options);
        columns.push(ColumnChunk {
            meta_data: Some(ColumnMetaData {
                codec: options.codec,
                path_in_schema: self.schema.path.clone(),
                type_: self.values.parquet_type(),
                ..ColumnMetaData::default()
            }),
            ..ColumnChunk::default()
        });
    }

    /// Starts a new page after the current one.
    fn push_page(&mut self, page: &mut usize) {
        let info = &self.page_info[*page];
        let offset = info.offset + info.row_count;
        self.page_info.push(PageInformation {
            offset,
            ..PageInformation::default()
        });
        *page += 1;
    }

    /// `PrimitiveColumnWriter::Prepare`.
    fn prepare(
        &mut self,
        parent: Option<&Levels>,
        vector: &Vector,
        count: usize,
        can_span_pages: bool,
    ) -> Result<()> {
        let vcount = parent.map_or(count, |parent| {
            parent.definition.len() - self.levels.definition.len()
        });
        let parent_index = self.levels.definition.len();
        let can_have_nulls = self.can_have_nulls();
        let max_define = self.schema.max_define;
        handle_repeat_levels(&mut self.levels, parent);
        handle_define_levels(
            &mut self.levels,
            parent,
            vector,
            count,
            max_define,
            max_define.wrapping_sub(1),
            can_have_nulls,
        )?;
        self.num_values += vcount as i64;
        let page_size_limit = self.page_size_limit;
        // Which entries hold no value of this column.
        let is_empty = parent
            .and_then(|parent| parent.is_empty.get(parent_index..))
            .unwrap_or_default();
        let validity = vector.validity();
        let mut page = self.page_info.len() - 1;
        let empty_count: usize = is_empty.iter().map(|&is_empty| usize::from(is_empty != 0)).sum();
        let values = vcount - empty_count;
        let valid = validity.count_valid(0..values);
        if valid == 0 || self.values.is_constant_size() {
            let size = if valid == 0 { 0 } else { self.values.row_size(vector, 0) * valid };
            let info = &mut self.page_info[page];
            if info.estimated_page_size + size < page_size_limit {
                // No value has to be looked at: they fit on the current page.
                info.row_count += vcount;
                info.empty_count += empty_count;
                info.null_count += values - valid;
                info.estimated_page_size += size;
                return Ok(());
            }
        }
        let mut vector_index = 0;
        for i in 0..vcount {
            if i == 0 && !can_span_pages && self.write_page_index {
                // A vector that cannot span pages (the values of lists) starts on a new page when
                // the current one is full, so that every page begins at a row boundary.
                let info = &self.page_info[page];
                if info.row_count > 0 && info.estimated_page_size >= page_size_limit {
                    self.push_page(&mut page);
                }
            }
            self.page_info[page].row_count += 1;
            if is_empty.get(i).is_some_and(|&is_empty| is_empty != 0) {
                self.page_info[page].empty_count += 1;
                continue;
            }
            if validity.is_valid(vector_index) {
                let row_size = self.values.row_size(vector, vector_index);
                let info = &mut self.page_info[page];
                info.estimated_page_size += row_size;
                // A vector that cannot span pages splits after its first value, unless the page
                // index made it start on a fresh page above.
                if info.estimated_page_size >= page_size_limit
                    && (can_span_pages || (i == 0 && !self.write_page_index))
                {
                    self.push_page(&mut page);
                }
            } else {
                self.page_info[page].null_count += 1;
            }
            vector_index += 1;
        }
        Ok(())
    }

    /// `PrimitiveColumnWriter::BeginWrite`.
    fn begin_write(&mut self, options: &WriterOptions) -> Result<()> {
        self.values.init_stats();
        if let Some(last) = self.page_info.last()
            && last.row_count == 0
        {
            self.page_info.pop();
        }
        let encoding = self.values.encoding();
        for index in 0..self.page_info.len() {
            let info = &self.page_info[index];
            let (offset, row_count, empty_count, capacity) = (
                info.offset,
                info.row_count,
                info.empty_count,
                info.estimated_page_size.next_power_of_two().max(512),
            );
            let mut num_rows = 0;
            let mut null_count = 0;
            if self.write_page_index {
                // The page index needs the rows and NULLs of every page.
                num_rows = row_count;
                if self.schema.max_repeat > 0 {
                    // A repeated column has several values per row: a row starts at every
                    // repetition level of zero.
                    let levels = &self.levels.repetition[offset..offset + row_count];
                    num_rows = levels.iter().filter(|&&level| level == 0).count();
                    if self.levels.repetition.get(offset).is_some_and(|&level| level != 0) {
                        self.pages_start_at_rows = false;
                    }
                }
                if self.schema.max_define > 0 {
                    // Every value below the maximum definition level is a NULL (of the column or
                    // of a parent).
                    let max_define = self.schema.max_define;
                    null_count = self.levels.definition[offset..offset + row_count]
                        .iter()
                        .filter(|&&level| level != max_define)
                        .count();
                }
            }
            let buffer = self.take_buffer(capacity);
            self.pages.push(PageWrite {
                header: PageHeader {
                    type_: PageType::DATA_PAGE,
                    data_page_header: Some(DataPageHeader {
                        num_values: row_count as i32,
                        encoding,
                        definition_level_encoding: Encoding::RLE,
                        repetition_level_encoding: Encoding::RLE,
                        statistics: None,
                    }),
                    ..PageHeader::default()
                },
                buffer,
                compressed: Vec::new(),
                write_count: empty_count,
                max_write_count: row_count,
                num_rows,
                null_count,
                page_stats: None,
            });
        }
        self.next_page(options)
    }

    /// `WriteLevels`: RLE/bit-packed levels with their byte length in front; nothing for a
    /// REQUIRED column's definition levels or a column that is not repeated.
    fn write_levels(
        out: &mut Vec<u8>,
        levels: &[u16],
        max_value: u16,
        offset: usize,
        count: usize,
        no_nulls: bool,
    ) {
        if max_value == 0 || levels.is_empty() || count == 0 {
            return;
        }
        let mut encoder = RleBpEncoder::new(compute_bit_width(u64::from(max_value)));
        let mut intermediate = Vec::new();
        encoder.begin_write();
        if no_nulls {
            encoder.write_many(&mut intermediate, u32::from(levels[0]), count as u64);
        } else {
            encoder.write_levels(&mut intermediate, &levels[offset..offset + count]);
        }
        encoder.finish_write(&mut intermediate);
        out.extend_from_slice(&(intermediate.len() as u32).to_le_bytes());
        out.extend_from_slice(&intermediate);
    }

    /// `NextPage`: finishes the current page and starts the next one with its levels.
    fn next_page(&mut self, options: &WriterOptions) -> Result<()> {
        if self.current_page > 0 {
            self.flush_page(options)?;
        }
        if self.current_page >= self.pages.len() {
            self.current_page = self.pages.len() + 1;
            return Ok(());
        }
        let info = self.page_info[self.current_page].clone();
        let non_null = info.row_count - (info.empty_count + info.null_count);
        let page = &mut self.pages[self.current_page];
        self.current_page += 1;
        Self::write_levels(
            &mut page.buffer,
            &self.levels.repetition,
            self.schema.max_repeat,
            info.offset,
            info.row_count,
            false,
        );
        let no_nulls = self.levels.null_count + self.levels.parent_null_count == 0;
        Self::write_levels(
            &mut page.buffer,
            &self.levels.definition,
            self.schema.max_define,
            info.offset,
            info.row_count,
            no_nulls,
        );
        self.values.begin_page(non_null);
        Ok(())
    }

    /// `FlushPage`: completes and compresses the current page; with the page index its
    /// statistics are kept and merged into the column chunk's.
    fn flush_page(&mut self, options: &WriterOptions) -> Result<()> {
        if self.current_page > self.pages.len() || self.current_page == 0 {
            return Ok(());
        }
        let mut compressed = self.take_buffer(0);
        let page_stats = if self.write_page_index {
            self.values.take_stats()
        } else {
            None
        };
        if let Some(stats) = &page_stats {
            match &mut self.chunk_stats {
                Some(chunk) => chunk.merge(stats.as_ref()),
                None => self.chunk_stats = Some(stats.boxed()),
            }
        }
        let page = &mut self.pages[self.current_page - 1];
        page.page_stats = page_stats;
        self.values.flush_page(&mut page.buffer)?;
        let uncompressed = page.buffer.len();
        if uncompressed > i32::MAX as usize {
            return Err(Error::internal(format!(
                "Parquet writer: {uncompressed} uncompressed page size out of range for type integer"
            )));
        }
        page.header.uncompressed_page_size = uncompressed as i32;
        compress(
            options.codec,
            &page.buffer,
            options.compression_level,
            &mut compressed,
        )?;
        page.header.compressed_page_size = compressed.len() as i32;
        page.compressed = compressed;
        let buffer = std::mem::take(&mut page.buffer);
        self.recycle_buffer(buffer);
        Ok(())
    }

    /// `PrimitiveColumnWriter::Write`.
    fn write(&mut self, vector: &Vector, count: usize, options: &WriterOptions) -> Result<()> {
        let mut remaining = count;
        let mut offset = 0;
        while remaining > 0 {
            let index = self
                .current_page
                .checked_sub(1)
                .filter(|&index| index < self.pages.len())
                .ok_or_else(|| Error::internal("Writes are not correctly aligned!?"))?;
            let page = &mut self.pages[index];
            let write_count = remaining.min(page.max_write_count - page.write_count);
            if write_count == 0 {
                return Err(Error::internal("Writes are not correctly aligned!?"));
            }
            self.values
                .write_vector(&mut page.buffer, vector, offset, offset + write_count)?;
            page.write_count += write_count;
            if page.write_count == page.max_write_count {
                self.next_page(options)?;
            }
            offset += write_count;
            remaining -= write_count;
        }
        Ok(())
    }

    /// The statistics of the column chunk: the merged page statistics with the page index,
    /// else the writer's.
    fn chunk_statistics(&self) -> Option<&dyn WriterStatistics> {
        if self.write_page_index {
            return self.chunk_stats.as_deref().or_else(|| self.values.stats());
        }
        self.values.stats()
    }

    /// `SetParquetStatistics`.
    fn statistics(&self, meta: &mut ColumnMetaData) {
        for page in &self.pages {
            match page.header.type_ {
                PageType::DATA_PAGE | PageType::DATA_PAGE_V2 => {
                    if let Some(header) = &page.header.data_page_header {
                        if !meta.encodings.contains(&header.encoding) {
                            meta.encodings.push(header.encoding);
                        }
                        add_encoding_stat(meta, page.header.type_, header.encoding);
                    }
                }
                PageType::DICTIONARY_PAGE => {
                    if let Some(header) = &page.header.dictionary_page_header {
                        add_encoding_stat(meta, page.header.type_, header.encoding);
                    }
                }
                _ => {}
            }
        }
        let Some(stats) = self.chunk_statistics() else {
            return;
        };
        // A NULL ancestor counts as a NULL of this column.
        let null_count = self.levels.null_count + self.levels.parent_null_count;
        let mut statistics = meta.statistics.take().unwrap_or_default();
        statistics.null_count = Some(null_count as i64);
        if !stats.has_nan() {
            let min = stats.min();
            if !min.is_empty() {
                statistics.min = Some(crate::thrift::Binary(min));
            }
            let max = stats.max();
            if !max.is_empty() {
                statistics.max = Some(crate::thrift::Binary(max));
            }
            if stats.has_stats() {
                statistics.min_value = Some(crate::thrift::Binary(stats.min_value()));
                statistics.is_min_value_exact = Some(stats.min_is_exact());
                statistics.max_value = Some(crate::thrift::Binary(stats.max_value()));
                statistics.is_max_value_exact = Some(stats.max_is_exact());
            }
        }
        if self.values.has_dictionary() {
            statistics.distinct_count = Some(self.values.dictionary_size() as i64);
        }
        if matches!(meta.type_, Type::FLOAT | Type::DOUBLE) {
            statistics.nan_count = Some(stats.nan_count() as i64);
        }
        meta.statistics = Some(statistics);
    }

    /// `AddPageToPageIndex`: the location, first row and bounds of a data page.
    fn add_page_to_page_index(
        page: &PageWrite,
        page_offset: u64,
        header_size: u64,
        index: &mut PageIndexEntry,
        first_row_index: &mut u64,
    ) {
        index.offset_index.page_locations.push(PageLocation {
            offset: page_offset as i64,
            compressed_page_size: (header_size + page.compressed.len() as u64) as i32,
            first_row_index: *first_row_index as i64,
        });
        *first_row_index += page.num_rows as u64;
        // A page without any value has no bounds (nor has a type without statistics, which
        // rules out the ColumnIndex in `finalize_page_index`).
        let stats = page.page_stats.as_deref();
        let null_page = stats.is_none_or(|stats| !stats.has_stats());
        let column_index = &mut index.column_index;
        column_index.null_pages.push(null_page);
        let (min, max) = match stats {
            Some(stats) if !null_page => (stats.min_value(), stats.max_value()),
            _ => (Vec::new(), Vec::new()),
        };
        column_index.min_values.push(crate::thrift::Binary(min));
        column_index.max_values.push(crate::thrift::Binary(max));
        column_index
            .null_counts
            .get_or_insert_with(Vec::new)
            .push(page.null_count as i64);
    }

    /// `FinalizePageIndex`: whether the `ColumnIndex` can be written, and its boundary order.
    fn finalize_page_index(&self, index: &mut PageIndexEntry) {
        index.has_column_index = true;
        let mut previous: Option<&dyn WriterStatistics> = None;
        let (mut ascending, mut descending) = (true, true);
        let mut page_index = 0;
        for page in &self.pages {
            if !matches!(page.header.type_, PageType::DATA_PAGE | PageType::DATA_PAGE_V2) {
                continue;
            }
            let stats = page.page_stats.as_deref();
            let null_page = index.column_index.null_pages[page_index];
            page_index += 1;
            // A page with values but without statistics, or with NaN values, rules out the
            // ColumnIndex (it cannot express them).
            let page_has_values = page.null_count < page.max_write_count;
            if (null_page && page_has_values) || stats.is_some_and(WriterStatistics::has_nan) {
                index.has_column_index = false;
                return;
            }
            if null_page {
                continue;
            }
            let Some(stats) = stats else {
                continue;
            };
            if let Some(previous) = previous {
                let (min, max) = (previous.compare_min(stats), previous.compare_max(stats));
                ascending = ascending && min.is_le() && max.is_le();
                descending = descending && min.is_ge() && max.is_ge();
            }
            previous = Some(stats);
        }
        index.column_index.boundary_order = if ascending {
            BoundaryOrder::ASCENDING
        } else if descending {
            BoundaryOrder::DESCENDING
        } else {
            BoundaryOrder::UNORDERED
        };
    }

    /// `PrimitiveColumnWriter::FinalizeWrite`.
    fn finalize_write(
        &mut self,
        columns: &mut [ColumnChunk],
        total_byte_size: &mut i64,
        sink: &mut FileSink,
        options: &WriterOptions,
        output: &mut Vec<FinishedColumn>,
    ) -> Result<()> {
        self.flush_page(options)?;
        let start_offset = sink.written();
        let column = columns
            .get_mut(self.column_index)
            .ok_or_else(|| Error::internal("column chunk not registered"))?;
        let mut meta = column.meta_data.take().unwrap_or_default();
        meta.num_values = self.num_values;
        let mut bloom_filter = None;
        if self.values.has_dictionary() {
            // The distinct count is part of the statistics written below.
            meta.dictionary_page_offset = Some(start_offset as i64);
            let dictionary = self.values.flush_dictionary(options)?;
            // `FlushDictionary` updates the chunk's statistics (an ENUM's come from its
            // dictionary): with the page index those are the merged page statistics.
            if self.write_page_index
                && let (Some(chunk), Some(stats)) = (&mut self.chunk_stats, self.values.stats())
            {
                chunk.merge(stats);
            }
            bloom_filter = dictionary.bloom_filter;
            let mut compressed = Vec::new();
            compress(
                options.codec,
                &dictionary.page,
                options.compression_level,
                &mut compressed,
            )?;
            self.pages.insert(
                0,
                PageWrite {
                    header: PageHeader {
                        type_: PageType::DICTIONARY_PAGE,
                        uncompressed_page_size: dictionary.page.len() as i32,
                        compressed_page_size: compressed.len() as i32,
                        dictionary_page_header: Some(DictionaryPageHeader {
                            num_values: dictionary.count as i32,
                            encoding: Encoding::PLAIN,
                            // DuckDB sets `is_sorted = false` without marking it set.
                            is_sorted: None,
                        }),
                        ..PageHeader::default()
                    },
                    buffer: Vec::new(),
                    compressed,
                    write_count: 0,
                    max_write_count: 0,
                    num_rows: 0,
                    null_count: 0,
                    page_stats: None,
                },
            );
        }
        meta.data_page_offset = 0;
        self.statistics(&mut meta);
        let mut total_uncompressed = 0u64;
        let mut page_index = PageIndexEntry::default();
        let mut first_row_index = 0u64;
        for page in &self.pages {
            let is_data_page = matches!(page.header.type_, PageType::DATA_PAGE | PageType::DATA_PAGE_V2);
            let page_offset = sink.written();
            if meta.data_page_offset == 0 && is_data_page {
                meta.data_page_offset = page_offset as i64;
            }
            sink.write_thrift(&page.header)?;
            let header_size = sink.written() - page_offset;
            if self.write_page_index && is_data_page {
                Self::add_page_to_page_index(page, page_offset, header_size, &mut page_index, &mut first_row_index);
            }
            total_uncompressed += header_size;
            total_uncompressed += page.header.uncompressed_page_size as u64;
            sink.write_data(&page.compressed)?;
        }
        meta.total_compressed_size = (sink.written() - start_offset) as i64;
        meta.total_uncompressed_size = total_uncompressed as i64;
        *total_byte_size += meta.total_uncompressed_size;
        // A chunk with a single page carries no page index: the footer statistics already
        // describe that page.
        let page_index = (self.write_page_index
            && self.pages_start_at_rows
            && page_index.offset_index.page_locations.len() > 1)
            .then(|| {
                self.finalize_page_index(&mut page_index);
                page_index
            });
        let stats = self.chunk_statistics();
        let has_nan = stats.is_some_and(WriterStatistics::has_nan);
        let geo = stats.and_then(WriterStatistics::geo_stats).copied();
        if let Some(geo) = &geo
            && options.geoparquet_version.native()
        {
            meta.geospatial_statistics = Some(geo.to_thrift());
        }
        output.push(FinishedColumn {
            geo: geo.map(|geo| (self.schema.name.clone(), self.schema.logical_type.clone(), geo)),
            column_index: self.column_index,
            has_nan,
            can_have_nan: stats.is_some_and(WriterStatistics::can_have_nan),
            nan_count: stats.map_or(0, WriterStatistics::nan_count),
            nan_min_max: stats
                .filter(|stats| has_nan && stats.has_stats())
                .map(|stats| (stats.min(), stats.max(), stats.min_is_exact(), stats.max_is_exact())),
            bloom_filter,
            page_index,
        });
        for page in std::mem::take(&mut self.pages) {
            self.recycle_buffer(page.compressed);
        }
        column.meta_data = Some(meta);
        Ok(())
    }
}

/// `add_encoding_stat`: counts a page of `page_type` and `encoding` in `encoding_stats`.
fn add_encoding_stat(meta: &mut ColumnMetaData, page_type: PageType, encoding: Encoding) {
    let stats = meta.encoding_stats.get_or_insert_with(Vec::new);
    if let Some(stat) = stats
        .iter_mut()
        .find(|stat| stat.page_type == page_type && stat.encoding == encoding)
    {
        stat.count += 1;
        return;
    }
    stats.push(crate::thrift::PageEncodingStats {
        page_type,
        encoding,
        count: 1,
    });
}

/// `GetTimestampIsAdjustedToUTC`.
fn adjusted_to_utc(ty: &LogicalType, options: &WriterOptions) -> bool {
    match options.timestamp_is_adjusted_to_utc {
        super::TimestampIsAdjustedToUtc::Auto => {
            matches!(ty.id(), LogicalTypeId::TimestampTz | LogicalTypeId::TimestampTzNs)
        }
        super::TimestampIsAdjustedToUtc::AlwaysTrue => true,
        super::TimestampIsAdjustedToUtc::AlwaysFalse => false,
    }
}

/// `ParquetWriter::SetSchemaProperties`: the converted/logical type annotations.
pub fn set_schema_properties(ty: &LogicalType, element: &mut SchemaElement, options: &WriterOptions) {
    use crate::thrift::{
        DecimalType, JsonType, LogicalType as ParquetLogicalType, MicroSeconds, MilliSeconds, NanoSeconds,
        TimeType, TimeUnit, TimestampType, UuidType,
    };
    if ty.id() == LogicalTypeId::Geometry {
        // Native geometry columns, except for GeoParquet 1 files.
        if options.geoparquet_version.native() {
            element.logical_type = Some(ParquetLogicalType {
                geometry: Some(crate::thrift::GeometryType {
                    crs: crate::geo::type_crs(ty).map(str::to_owned),
                }),
                ..ParquetLogicalType::default()
            });
        }
        return;
    }
    if ty.alias().is_some_and(|alias| alias.as_bytes() == b"JSON") && ty.id() == LogicalTypeId::Varchar {
        element.converted_type = Some(ConvertedType::JSON);
        element.logical_type = Some(ParquetLogicalType {
            json: Some(JsonType {}),
            ..ParquetLogicalType::default()
        });
        return;
    }
    let micros = || TimeUnit {
        micros: Some(MicroSeconds {}),
        ..TimeUnit::default()
    };
    match ty.id() {
        LogicalTypeId::SqlNull => {
            element.logical_type = Some(ParquetLogicalType {
                unknown: Some(crate::thrift::NullType {}),
                ..ParquetLogicalType::default()
            });
        }
        LogicalTypeId::TinyInt => element.converted_type = Some(ConvertedType::INT_8),
        LogicalTypeId::SmallInt => element.converted_type = Some(ConvertedType::INT_16),
        LogicalTypeId::Integer => element.converted_type = Some(ConvertedType::INT_32),
        LogicalTypeId::BigInt => element.converted_type = Some(ConvertedType::INT_64),
        LogicalTypeId::UTinyInt => element.converted_type = Some(ConvertedType::UINT_8),
        LogicalTypeId::USmallInt => element.converted_type = Some(ConvertedType::UINT_16),
        LogicalTypeId::UInteger => element.converted_type = Some(ConvertedType::UINT_32),
        LogicalTypeId::UBigInt => element.converted_type = Some(ConvertedType::UINT_64),
        LogicalTypeId::Date => element.converted_type = Some(ConvertedType::DATE),
        LogicalTypeId::TimeTz | LogicalTypeId::Time => {
            element.converted_type = Some(ConvertedType::TIME_MICROS);
            element.logical_type = Some(ParquetLogicalType {
                time: Some(TimeType {
                    is_adjusted_to_utc: ty.id() == LogicalTypeId::TimeTz,
                    unit: micros(),
                }),
                ..ParquetLogicalType::default()
            });
        }
        LogicalTypeId::TimeNs => {
            element.logical_type = Some(ParquetLogicalType {
                time: Some(TimeType {
                    is_adjusted_to_utc: false,
                    unit: TimeUnit {
                        nanos: Some(NanoSeconds {}),
                        ..TimeUnit::default()
                    },
                }),
                ..ParquetLogicalType::default()
            });
        }
        // INT96 timestamps carry no type annotations.
        LogicalTypeId::TimestampTz
        | LogicalTypeId::Timestamp
        | LogicalTypeId::TimestampSec
        | LogicalTypeId::TimestampNs
        | LogicalTypeId::TimestampTzNs
        | LogicalTypeId::TimestampMs
            if options.write_timestamp_as_int96 => {}
        LogicalTypeId::TimestampTz | LogicalTypeId::Timestamp | LogicalTypeId::TimestampSec => {
            element.converted_type = Some(ConvertedType::TIMESTAMP_MICROS);
            element.logical_type = Some(ParquetLogicalType {
                timestamp: Some(TimestampType {
                    is_adjusted_to_utc: adjusted_to_utc(ty, options),
                    unit: micros(),
                }),
                ..ParquetLogicalType::default()
            });
        }
        LogicalTypeId::TimestampNs | LogicalTypeId::TimestampTzNs => {
            element.logical_type = Some(ParquetLogicalType {
                timestamp: Some(TimestampType {
                    is_adjusted_to_utc: adjusted_to_utc(ty, options),
                    unit: TimeUnit {
                        nanos: Some(NanoSeconds {}),
                        ..TimeUnit::default()
                    },
                }),
                ..ParquetLogicalType::default()
            });
        }
        LogicalTypeId::TimestampMs => {
            element.converted_type = Some(ConvertedType::TIMESTAMP_MILLIS);
            element.logical_type = Some(ParquetLogicalType {
                timestamp: Some(TimestampType {
                    is_adjusted_to_utc: adjusted_to_utc(ty, options),
                    unit: TimeUnit {
                        millis: Some(MilliSeconds {}),
                        ..TimeUnit::default()
                    },
                }),
                ..ParquetLogicalType::default()
            });
        }
        LogicalTypeId::Enum | LogicalTypeId::Varchar => element.converted_type = Some(ConvertedType::UTF8),
        LogicalTypeId::Interval => {
            element.type_length = Some(12);
            element.converted_type = Some(ConvertedType::INTERVAL);
        }
        LogicalTypeId::Uuid => {
            element.type_length = Some(16);
            element.logical_type = Some(ParquetLogicalType {
                uuid: Some(UuidType {}),
                ..ParquetLogicalType::default()
            });
        }
        LogicalTypeId::Decimal => {
            let (width, scale) = ty.decimal_properties().unwrap_or((18, 3));
            element.converted_type = Some(ConvertedType::DECIMAL);
            element.precision = Some(i32::from(width));
            element.scale = Some(i32::from(scale));
            if ty.physical_type() == roastedduck_types::PhysicalType::Int128 {
                element.type_length = Some(16);
            }
            element.logical_type = Some(ParquetLogicalType {
                decimal: Some(DecimalType {
                    scale: i32::from(scale),
                    precision: i32::from(width),
                }),
                ..ParquetLogicalType::default()
            });
        }
        _ => {}
    }
}

/// `ParquetWriter::TryGetParquetType`.
pub fn try_parquet_type(ty: &LogicalType) -> Option<Type> {
    use LogicalTypeId as L;
    Some(match ty.id() {
        L::Boolean => Type::BOOLEAN,
        L::TinyInt | L::SmallInt | L::Integer | L::Date | L::UTinyInt | L::USmallInt | L::UInteger => {
            Type::INT32
        }
        L::Float => Type::FLOAT,
        L::Double | L::UHugeInt | L::HugeInt => Type::DOUBLE,
        L::Enum | L::Blob | L::Varchar | L::Geometry => Type::BYTE_ARRAY,
        L::BigInt
        | L::UBigInt
        | L::Time
        | L::TimeNs
        | L::TimeTz
        | L::Timestamp
        | L::TimestampTz
        | L::TimestampMs
        | L::TimestampNs
        | L::TimestampTzNs
        | L::TimestampSec => Type::INT64,
        L::Interval | L::Uuid => Type::FIXED_LEN_BYTE_ARRAY,
        L::SqlNull => Type::INT32,
        L::Decimal => match ty.physical_type() {
            roastedduck_types::PhysicalType::Int16 | roastedduck_types::PhysicalType::Int32 => Type::INT32,
            roastedduck_types::PhysicalType::Int64 => Type::INT64,
            _ => Type::FIXED_LEN_BYTE_ARRAY,
        },
        _ => return None,
    })
}
