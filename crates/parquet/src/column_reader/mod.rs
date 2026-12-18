//! Column readers (DuckDB's `ColumnReader` hierarchy): a tree mirroring the column
//! schema whose leaves decode pages of one column chunk and whose inner nodes assemble
//! LIST and STRUCT values from definition and repetition levels.

mod leaf;
mod nested;
pub mod values;

use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_types::{LogicalType, Vector};

pub use leaf::LeafReader;
pub use nested::{ListReader, StructReader};

use crate::file::ParquetFile;
use crate::schema::{ColumnSchema, SchemaKind};
use crate::thrift::{FileMetaData, RowGroup};

/// What every reader of a file shares.
#[derive(Debug, Clone)]
pub struct ReaderContext {
    pub file: Arc<ParquetFile>,
    pub file_name: Arc<[u8]>,
    pub metadata: Arc<FileMetaData>,
    /// How to decrypt the pages of an encrypted file.
    pub decryption: Option<Arc<crate::crypto::FileDecryption>>,
    /// Whether the file is read in the prefetch mode: row groups (or their columns) are
    /// read whole through the external file cache; else each page header is read through
    /// it (`ParquetReaderScanState::prefetch_mode`).
    pub prefetch: bool,
    /// What happens to invalid UTF-8 in VARCHAR columns (`utf8_validation`).
    pub utf8_validation: crate::schema::Utf8Validation,
}

/// A node of the reader tree.
#[derive(Debug)]
pub enum ColumnReader {
    Leaf(Box<LeafReader>),
    List(Box<ListReader>),
    Struct(StructReader),
    /// `RowNumberColumnReader`: the row's index in the file.
    RowNumber(RowNumberReader),
    /// `GeometryColumnReader`: WKB values validated and made little-endian
    /// (`ST_GeomFromWKB` over a BLOB column).
    Geometry(Box<GeometryReader>),
    /// `VariantColumnReader`.
    Variant(Box<VariantReader>),
    /// An INT96 column read as STRUCT(date DATE, time `TIME_NS`) (`int96_as='struct'`: an
    /// `ExpressionColumnReader` with `__internal_int96_as_struct` over the raw 12 bytes).
    Int96Struct(Box<Int96StructReader>),
}

/// The reader of an INT96 column as STRUCT(date, time): the raw 12 bytes are read as a
/// BLOB and split into the Julian day and the nanoseconds of the day.
#[derive(Debug)]
pub struct Int96StructReader {
    blob: LeafReader,
    logical_type: LogicalType,
    scratch: Option<Vector>,
}

impl Int96StructReader {
    fn read(
        &mut self,
        num_values: usize,
        defines: &mut [u8],
        repeats: &mut [u8],
        result: &mut Vector,
    ) -> Result<usize> {
        use roastedduck_types::{Date, TimeNs, Value};
        let mut blobs = self.scratch.take().unwrap_or_else(|| {
            Vector::flat(LogicalType::BLOB, roastedduck_common::STANDARD_VECTOR_SIZE)
        });
        let read = self.blob.read(num_values, defines, repeats, &mut blobs)?;
        if result.logical_type() != &self.logical_type {
            *result = Vector::flat(self.logical_type.clone(), roastedduck_common::STANDARD_VECTOR_SIZE);
        }
        for row in 0..read {
            if blobs.is_null(row) {
                result.set_value(row, &Value::null(self.logical_type.clone()))?;
                continue;
            }
            let bytes = blobs.string_bytes(row);
            if bytes.len() != 12 {
                return Err(Error::invalid_input("Int96 timestamp is out of range"));
            }
            let date = values::impala_to_date(bytes)?;
            let time = values::impala_to_time_ns(bytes)?;
            result.set_value(
                row,
                &Value::struct_value(vec![
                    ("date".into(), Value::date(Date(date))),
                    ("time".into(), Value::time_ns(TimeNs(time))),
                ]),
            )?;
        }
        self.scratch = Some(blobs);
        Ok(read)
    }
}

/// The reader of a VARIANT column (`VariantColumnReader`): its `metadata`, `value` and
/// optional `typed_value` children.
#[derive(Debug)]
pub struct VariantReader {
    children: Vec<ColumnReader>,
    metadata_index: usize,
    value_index: usize,
    max_define: u8,
}

impl VariantReader {
    fn read(
        &mut self,
        num_values: usize,
        defines: &mut [u8],
        repeats: &mut [u8],
        result: &mut Vector,
    ) -> Result<usize> {
        // The children may leave the levels untouched when all their values are valid.
        defines[..num_values].fill(self.max_define);
        let mut vectors = Vec::with_capacity(self.children.len());
        let mut counts = Vec::with_capacity(self.children.len());
        for child in &mut self.children {
            let mut vector = Vector::flat(
                child.logical_type(),
                roastedduck_common::STANDARD_VECTOR_SIZE.max(num_values),
            );
            counts.push(child.read(num_values, defines, repeats, &mut vector)?);
            vectors.push(vector);
        }
        let (metadata_count, value_count) = (counts[self.metadata_index], counts[self.value_index]);
        if metadata_count != value_count {
            return Err(Error::invalid_input(
                "The Variant column did not contain the same amount of values for 'metadata' and 'value'",
            ));
        }
        let typed_value = vectors.get(2);
        if counts.get(2).is_some_and(|&count| count != value_count) {
            return Err(Error::invalid_input(
                "The shredded Variant column did not contain the same amount of values for 'typed_value' and 'value'",
            ));
        }
        crate::variant::read::convert_column(
            &vectors[self.metadata_index],
            &vectors[self.value_index],
            typed_value,
            num_values,
            result,
        )?;
        Ok(value_count)
    }
}

/// The reader of a GEOMETRY column (`ExpressionColumnReader` with `ST_GeomFromWKB`).
#[derive(Debug)]
pub struct GeometryReader {
    blob: LeafReader,
    logical_type: LogicalType,
    /// The BLOB values of the last read.
    scratch: Option<Vector>,
}

impl GeometryReader {
    fn read(
        &mut self,
        num_values: usize,
        defines: &mut [u8],
        repeats: &mut [u8],
        result: &mut Vector,
    ) -> Result<usize> {
        let mut blobs = self.scratch.take().unwrap_or_else(|| {
            Vector::flat(
                self.blob.logical_type().clone(),
                roastedduck_common::STANDARD_VECTOR_SIZE,
            )
        });
        let read = self.blob.read(num_values, defines, repeats, &mut blobs)?;
        if result.logical_type() != &self.logical_type || result.kind() != roastedduck_types::VectorKind::Flat
        {
            *result = Vector::flat(
                self.logical_type.clone(),
                roastedduck_common::STANDARD_VECTOR_SIZE,
            );
        }
        let capacity = result.capacity();
        for row in 0..read {
            if blobs.is_null(row) {
                result.validity_mut().set_invalid(row, capacity);
                continue;
            }
            result.validity_mut().set_valid(row);
            let converted =
                roastedduck_types::geometry::from_binary(blobs.string_bytes(row), true)?.unwrap_or_default();
            let stored = result.add_string(&converted);
            result.values_mut::<roastedduck_types::StringT>()[row] = stored;
        }
        self.scratch = Some(blobs);
        Ok(read)
    }
}

/// `RowNumberColumnReader`.
#[derive(Debug, Default)]
pub struct RowNumberReader {
    row_group_offset: i64,
}

impl ColumnReader {
    /// `ColumnReader::CreateReader` / `ParquetReader::CreateReaderRecursive`: readers for
    /// `schema`; `projection` lists the (struct) children to read, empty for all.
    pub fn create(
        context: &ReaderContext,
        schema: &ColumnSchema,
        projection: &[ChildProjection],
    ) -> Result<Self> {
        match schema.kind {
            SchemaKind::FileRowNumber => Ok(Self::RowNumber(RowNumberReader::default())),
            SchemaKind::Geometry => {
                let blob = schema
                    .children
                    .first()
                    .ok_or_else(|| Error::internal("GEOMETRY column without its BLOB child"))?;
                Ok(Self::Geometry(Box::new(GeometryReader {
                    blob: LeafReader::new(context, blob)?,
                    logical_type: schema.logical_type.clone(),
                    scratch: None,
                })))
            }
            SchemaKind::Variant => {
                // `CreateReaderRecursive` and the `VariantColumnReader` constructor: the first
                // two children are 'metadata' and 'value', in either order.
                if schema.children.len() < 2 {
                    return Err(Error::internal(
                        "VARIANT schema type used for a non-variant type column",
                    ));
                }
                let (metadata_index, value_index) =
                    match (schema.children[0].name.as_bytes(), schema.children[1].name.as_bytes()) {
                        (b"metadata", b"value") => (0, 1),
                        (b"value", b"metadata") => (1, 0),
                        _ => {
                            return Err(Error::new_bytes(
                                roastedduck_common::ErrorKind::DataCorruption,
                                roastedduck_common::byte_format!(
                                    "Failed to read file \"{}\": the Variant column must have 'metadata' and 'value' as the first two columns",
                                    context.file_name
                                ),
                            ));
                        }
                    };
                let children = schema
                    .children
                    .iter()
                    .map(|child| Self::create(context, child, &[]))
                    .collect::<Result<Vec<_>>>()?;
                Ok(Self::Variant(Box::new(VariantReader {
                    children,
                    metadata_index,
                    value_index,
                    max_define: schema.max_define,
                })))
            }
            SchemaKind::Column => {
                if schema.children.is_empty() {
                    if schema.parquet_type == crate::thrift::Type::INT96 && schema.logical_type.is_struct() {
                        // `CreateInt96StructReader`: the raw INT96 value read as a BLOB.
                        let mut blob_schema = schema.clone();
                        blob_schema.logical_type = LogicalType::BLOB;
                        return Ok(Self::Int96Struct(Box::new(Int96StructReader {
                            blob: LeafReader::new(context, &blob_schema)?,
                            logical_type: schema.logical_type.clone(),
                            scratch: None,
                        })));
                    }
                    return Ok(Self::Leaf(Box::new(LeafReader::new(context, schema)?)));
                }
                let mut children: Vec<Option<ColumnReader>> = Vec::with_capacity(schema.children.len());
                if projection.is_empty() {
                    for child in &schema.children {
                        children.push(Some(Self::create(context, child, &[])?));
                    }
                } else {
                    children.resize_with(schema.children.len(), || None);
                    for child in projection {
                        let child_schema = schema
                            .children
                            .get(child.index)
                            .ok_or_else(|| Error::internal("projected struct field out of range"))?;
                        children[child.index] = Some(Self::create(context, child_schema, &child.children)?);
                    }
                }
                match schema.logical_type.id() {
                    roastedduck_types::LogicalTypeId::List | roastedduck_types::LogicalTypeId::Map => {
                        let child = children
                            .into_iter()
                            .next()
                            .flatten()
                            .ok_or_else(|| Error::internal("LIST reader without a child"))?;
                        Ok(Self::List(Box::new(ListReader::new(schema, child))))
                    }
                    roastedduck_types::LogicalTypeId::Struct | roastedduck_types::LogicalTypeId::Tuple => {
                        Ok(Self::Struct(StructReader::new(schema, children)))
                    }
                    _ => Err(Error::internal(
                        "Unsupported schema type for schema with children",
                    )),
                }
            }
        }
    }

    /// The DuckDB type this reader produces.
    pub fn logical_type(&self) -> LogicalType {
        match self {
            Self::Leaf(leaf) => leaf.logical_type().clone(),
            Self::List(list) => list.logical_type().clone(),
            Self::Struct(node) => node.logical_type().clone(),
            Self::RowNumber(_) => LogicalType::BIGINT,
            Self::Geometry(reader) => reader.logical_type.clone(),
            Self::Int96Struct(reader) => reader.logical_type.clone(),
            Self::Variant(_) => LogicalType::variant(),
        }
    }

    /// `InitializeRead`: positions the reader at row group `row_group_index`.
    pub fn initialize_read(
        &mut self,
        row_group_index: usize,
        row_group: &RowGroup,
        context: &ReaderContext,
    ) -> Result<()> {
        match self {
            Self::Leaf(leaf) => leaf.initialize_read(row_group),
            Self::Geometry(reader) => reader.blob.initialize_read(row_group),
            Self::Int96Struct(reader) => reader.blob.initialize_read(row_group),
            Self::Variant(reader) => reader
                .children
                .iter_mut()
                .try_for_each(|child| child.initialize_read(row_group_index, row_group, context)),
            Self::List(list) => list.initialize_read(row_group_index, row_group, context),
            Self::Struct(node) => node.initialize_read(row_group_index, row_group, context),
            Self::RowNumber(reader) => {
                // The row numbers come from the row count without reading a column chunk:
                // every column chunk has a value (or NULL) per row, so it cannot have fewer
                // values than the row group has rows.
                for column in &row_group.columns {
                    if let Some(meta) = &column.meta_data
                        && meta.num_values < row_group.num_rows
                    {
                        return Err(Error::new_bytes(
                            roastedduck_common::ErrorKind::DataCorruption,
                            roastedduck_common::byte_format!(
                                "Failed to read file \"{}\": metadata is corrupt. Column has {} values but row group has {} rows",
                                context.file_name,
                                meta.num_values,
                                row_group.num_rows
                            ),
                        ));
                    }
                }
                reader.row_group_offset = context
                    .metadata
                    .row_groups
                    .iter()
                    .take(row_group_index)
                    .map(|group| group.num_rows)
                    .sum();
                Ok(())
            }
        }
    }

    /// Reads `num_values` entries into `result`, writing their levels to
    /// `defines`/`repeats` (`Read`). Returns the number of entries read.
    pub fn read(
        &mut self,
        num_values: usize,
        defines: &mut [u8],
        repeats: &mut [u8],
        result: &mut Vector,
    ) -> Result<usize> {
        match self {
            Self::Leaf(leaf) => leaf.read(num_values, defines, repeats, result),
            Self::Geometry(reader) => reader.read(num_values, defines, repeats, result),
            Self::Int96Struct(reader) => reader.read(num_values, defines, repeats, result),
            Self::Variant(reader) => reader.read(num_values, defines, repeats, result),
            Self::List(list) => list.read(num_values, defines, repeats, result),
            Self::Struct(node) => node.read(num_values, defines, repeats, result),
            Self::RowNumber(reader) => {
                let values = result.values_mut::<i64>();
                for value in &mut values[..num_values] {
                    *value = reader.row_group_offset;
                    reader.row_group_offset += 1;
                }
                Ok(num_values)
            }
        }
    }

    /// Skips `num_values` entries, lazily (`Skip`).
    pub fn skip(&mut self, num_values: usize) {
        match self {
            Self::Leaf(leaf) => leaf.skip(num_values),
            Self::Geometry(reader) => reader.blob.skip(num_values),
            Self::Int96Struct(reader) => reader.blob.skip(num_values),
            Self::Variant(reader) => reader
                .children
                .iter_mut()
                .for_each(|child| child.skip(num_values)),
            Self::List(list) => list.skip(num_values),
            Self::Struct(node) => node.skip(num_values),
            Self::RowNumber(reader) => reader.row_group_offset += num_values as i64,
        }
    }

    /// The entries left in the current row group (`GroupRowsAvailable`).
    pub fn group_rows_available(&self) -> Result<u64> {
        match self {
            Self::Leaf(leaf) => Ok(leaf.group_rows_available()),
            Self::Geometry(reader) => Ok(reader.blob.group_rows_available()),
            Self::Int96Struct(reader) => Ok(reader.blob.group_rows_available()),
            Self::Variant(reader) => reader
                .children
                .first()
                .ok_or_else(|| Error::internal("No projected columns in struct?"))?
                .group_rows_available(),
            Self::List(list) => list.group_rows_available(),
            Self::Struct(node) => node.group_rows_available(),
            Self::RowNumber(_) => Ok(u64::MAX),
        }
    }

    /// Registers the column chunks of the current row group for prefetching
    /// (`RegisterPrefetch`), merging consecutive ones with `allow_merge`.
    pub fn register_prefetch(
        &self,
        buffer: &mut crate::file::ReadAheadBuffer,
        file: &ParquetFile,
        allow_merge: bool,
    ) -> Result<()> {
        match self {
            Self::Leaf(leaf) => leaf.register_prefetch(buffer, file, allow_merge),
            Self::Geometry(reader) => reader.blob.register_prefetch(buffer, file, allow_merge),
            Self::Int96Struct(reader) => reader.blob.register_prefetch(buffer, file, allow_merge),
            Self::Variant(reader) => reader
                .children
                .iter()
                .try_for_each(|child| child.register_prefetch(buffer, file, allow_merge)),
            Self::List(list) => list.child().register_prefetch(buffer, file, allow_merge),
            Self::Struct(node) => node
                .children
                .iter()
                .flatten()
                .try_for_each(|child| child.register_prefetch(buffer, file, allow_merge)),
            Self::RowNumber(_) => Ok(()),
        }
    }

    /// Reads the column chunks from the prefetched ranges that hold them
    /// (`ThriftFileTransport::read` from a read head).
    pub fn attach_read_heads(&mut self, buffer: &crate::file::ReadAheadBuffer) {
        match self {
            Self::Leaf(leaf) => leaf.attach_read_head(buffer),
            Self::Geometry(reader) => reader.blob.attach_read_head(buffer),
            Self::Int96Struct(reader) => reader.blob.attach_read_head(buffer),
            Self::Variant(reader) => reader
                .children
                .iter_mut()
                .for_each(|child| child.attach_read_heads(buffer)),
            Self::List(list) => list.child_mut().attach_read_heads(buffer),
            Self::Struct(node) => node
                .children
                .iter_mut()
                .flatten()
                .for_each(|child| child.attach_read_heads(buffer)),
            Self::RowNumber(_) => {}
        }
    }

    /// `GatherColumnChunks`: the column chunks this reader reads.
    pub fn gather_column_chunks(&self, column_chunks: &mut Vec<usize>) {
        match self {
            Self::Leaf(leaf) => column_chunks.push(leaf.column_index()),
            Self::Geometry(reader) => column_chunks.push(reader.blob.column_index()),
            Self::Int96Struct(reader) => column_chunks.push(reader.blob.column_index()),
            Self::Variant(reader) => {
                for child in &reader.children {
                    child.gather_column_chunks(column_chunks);
                }
            }
            Self::List(list) => list.child().gather_column_chunks(column_chunks),
            Self::Struct(node) => {
                for child in node.children.iter().flatten() {
                    child.gather_column_chunks(column_chunks);
                }
            }
            Self::RowNumber(_) => {}
        }
    }

    /// `InitializePageIndex`: the readers of non-repeated column chunks with an
    /// `OffsetIndex` skip the pages without rows that may match. Lists skip by reading.
    pub fn initialize_page_index(&mut self, page_index: &Arc<crate::page_index::RowGroupPageIndex>) {
        match self {
            Self::Leaf(leaf) => leaf.initialize_page_index(page_index),
            Self::Geometry(reader) => reader.blob.initialize_page_index(page_index),
            Self::Int96Struct(reader) => reader.blob.initialize_page_index(page_index),
            Self::Variant(reader) => {
                for child in &mut reader.children {
                    child.initialize_page_index(page_index);
                }
            }
            Self::Struct(node) => {
                for child in node.children.iter_mut().flatten() {
                    child.initialize_page_index(page_index);
                }
            }
            Self::List(_) | Self::RowNumber(_) => {}
        }
    }

    /// The compressed bytes this reader reads from the current row group.
    pub fn total_compressed_size(&self) -> u64 {
        match self {
            Self::Leaf(leaf) => leaf.total_compressed_size(),
            Self::Geometry(reader) => reader.blob.total_compressed_size(),
            Self::Int96Struct(reader) => reader.blob.total_compressed_size(),
            Self::Variant(reader) => reader
                .children
                .iter()
                .map(ColumnReader::total_compressed_size)
                .sum(),
            Self::List(list) => list.total_compressed_size(),
            Self::Struct(node) => node.total_compressed_size(),
            Self::RowNumber(_) => 0,
        }
    }
}

/// The struct fields to read below a column (DuckDB's nested `ColumnIndex`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChildProjection {
    pub index: usize,
    pub children: Vec<ChildProjection>,
}
