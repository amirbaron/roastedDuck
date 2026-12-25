//! The strings of a pandas column that Arrow stores, read from its chunks.

use crate::arrow::source::{resolve, take_array, take_schema, wrap_array, wrap_schema};
use crate::error::Result;
use pyo3::prelude::*;
use pyo3::types::PyTuple;
use roastedduck_arrow::ffi::{ArrowArrayWrapper, ArrowSchemaWrapper};
use roastedduck_arrow::{ArrowArrayPhysicalType, ArrowBatchImporter, ArrowTableSchema};
use roastedduck_common::Error;
use roastedduck_types::vector_ops::copy_rows;
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, Vector};
use std::sync::Arc;

/// Reading the chunks costs an export of each at every bind, where converting costs work for each
/// row, so a column with shorter chunks than this on average is cheaper to convert.
const ROWS_PER_CHUNK: usize = 50;

#[derive(Debug)]
pub struct ArrowStrings {
    schema: Arc<ArrowTableSchema>,
    /// Each a batch of one column; none is empty.
    chunks: Vec<Arc<ArrowArrayWrapper>>,
    /// The row each chunk starts at, and then the number of rows.
    starts: Vec<usize>,
}

impl ArrowStrings {
    /// The strings of an `ArrowStringArray`, or None when it has to be converted instead.
    pub fn of(array: &Bound<'_, PyAny>, name: &str, rows: usize) -> Result<Option<Self>> {
        let mut chunked = array.call_method0("__arrow_array__")?;
        // Before pyarrow 14 nothing exports through capsules.
        let kind = chunked.getattr("type")?;
        if kind.getattr_opt("__arrow_c_schema__")?.is_none() {
            return Ok(None);
        }
        let types = array.py().import("pyarrow.types")?;
        if types.call_method1("is_dictionary", (&kind,))?.is_truthy()? {
            // pandas 2 keeps the dictionary its array was built from, which it cannot convert before
            // pyarrow 25. Combining the chunks would merge their dictionaries into the original
            // index type, which a few hundred values overflow, so each is decoded by itself.
            chunked = chunked.call_method1("cast", (kind.getattr("value_type")?,))?;
        } else if rows < ROWS_PER_CHUNK * chunked.getattr("num_chunks")?.extract::<usize>()? {
            return Ok(None);
        }
        let subject = format!("column '{name}'");
        let capsule = chunked.getattr("type")?.call_method0("__arrow_c_schema__")?;
        let mut schema = ArrowSchemaWrapper {
            arrow_schema: take_schema(&capsule, &subject)?,
        };
        wrap_schema(&mut schema.arrow_schema);
        let schema = resolve(&schema.arrow_schema)?;
        let [column] = schema.columns() else {
            return Ok(None);
        };
        if column.duck_type(false).id() != LogicalTypeId::Varchar
            || column.physical_type() != ArrowArrayPhysicalType::Default
        {
            return Ok(None);
        }
        let mut strings = Self {
            schema: Arc::new(schema),
            chunks: Vec::new(),
            starts: vec![0],
        };
        let importer = strings.importer();
        let mut total = 0;
        for chunk in chunked.getattr("chunks")?.try_iter()? {
            let exported = chunk?.call_method0("__arrow_c_array__")?.cast_into::<PyTuple>()?;
            let array = take_array(&exported.get_item(1)?, &subject)?;
            let length = usize::try_from(array.arrow_array.length).unwrap_or(0);
            if length == 0 {
                continue;
            }
            total += length;
            strings.starts.push(total);
            // SAFETY: pyarrow follows the C data interface, and the array is of the type above.
            let batch = wrap_array(Arc::new(array));
            unsafe { importer.check(&batch.arrow_array) }?;
            strings.chunks.push(Arc::new(batch));
        }
        Ok(Some(strings))
    }

    pub fn rows(&self) -> usize {
        self.starts.last().copied().unwrap_or(0)
    }

    fn importer(&self) -> ArrowBatchImporter {
        ArrowBatchImporter::new(Arc::clone(&self.schema), vec![0])
    }

    pub fn read(&self, start: usize, count: usize) -> Result<Vector, Error> {
        if count == 0 {
            return Ok(Vector::flat(LogicalType::VARCHAR, 0));
        }
        let mut chunk = self.starts.partition_point(|&first| first <= start) - 1;
        let mut position = start - self.starts[chunk];
        let mut whole: Option<Vector> = None;
        let mut written = 0;
        while written < count {
            let rows = (self.starts[chunk + 1] - self.starts[chunk] - position).min(count - written);
            let mut importer = self.importer();
            importer.read(Arc::clone(&self.chunks[chunk]), position..position + rows, true);
            let piece = importer
                .next_chunk()?
                .map(DataChunk::into_columns)
                .and_then(|mut columns| columns.pop())
                .ok_or_else(|| Error::internal("a chunk of strings ended before its rows"))?;
            if rows == count {
                return Ok(piece);
            }
            let whole = whole.get_or_insert_with(|| Vector::flat(LogicalType::VARCHAR, count));
            copy_rows(&piece, 0, rows, whole, written)?;
            written += rows;
            chunk += 1;
            position = 0;
        }
        whole.ok_or_else(|| Error::internal("a column of strings without rows"))
    }
}
