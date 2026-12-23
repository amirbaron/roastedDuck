//! Rows of the server as chunks of vectors.
use roastedduck_buffer::{BufferManager, MemoryTag};
use roastedduck_common::{Result, STANDARD_VECTOR_SIZE};
use roastedduck_function::FunctionClient;
use roastedduck_postgres::RowStream;
use roastedduck_postgres::decode::Decoder;
use roastedduck_postgres::types::PostgresType;
use roastedduck_row::{ColumnDataAppendState, ColumnDataCollection, ColumnDataScanState};
use roastedduck_types::{DataChunk, LogicalType, Vector};
use std::sync::Arc;

use super::connection::ReadAs;
use super::text;

/// A column that is read: its type here and at the server.
pub(super) type ReadColumn = (LogicalType, PostgresType);

#[derive(Debug)]
enum Format {
    Binary(Vec<Decoder>),
    Text(Vec<PostgresType>),
}

/// The rows of one statement (`PostgresResultReader`).
#[derive(Debug)]
struct Reader {
    rows: RowStream,
    types: Vec<LogicalType>,
    format: Format,
    client: Arc<FunctionClient>,
}

impl Reader {
    fn next(&mut self) -> Result<Option<DataChunk>> {
        let interrupted = self.client.interrupt_flag();
        let interrupted = interrupted.as_deref();
        // A query without columns has one that nobody reads.
        let fields = self.types.len().max(1);
        let mut count = 0;
        let mut chunk = match &self.format {
            Format::Binary(_) => DataChunk::with_types(&self.types, STANDARD_VECTOR_SIZE),
            Format::Text(_) => text::columns(self.types.len()),
        };
        while count < STANDARD_VECTOR_SIZE {
            let format = &self.format;
            let read = self
                .rows
                .next_batch(fields, STANDARD_VECTOR_SIZE - count, interrupted, |batch| {
                    match format {
                        Format::Binary(decoders) => {
                            for (column, decoder) in decoders.iter().enumerate() {
                                decoder.read(batch, column, chunk.column_mut(column), count)?;
                            }
                        }
                        Format::Text(_) => text::read(batch, &mut chunk, count),
                    }
                    Ok(())
                })?;
            if read == 0 {
                break;
            }
            count += read;
        }
        if count == 0 {
            return Ok(None);
        }
        chunk.set_len(count);
        if let Format::Text(postgres) = &self.format {
            let columns = self
                .types
                .iter()
                .zip(postgres)
                .zip(chunk.columns())
                .map(|((ty, postgres), strings)| text::convert(strings, ty, postgres, count))
                .collect::<Result<Vec<Vector>>>()?;
            chunk = DataChunk::new(columns, count);
        }
        Ok(Some(chunk))
    }
}

/// A scan of the rows of one statement. While it reads from its connection, no other
/// statement can run there: [`Cursor::materialize`] ends that.
#[derive(Debug)]
pub(crate) struct Cursor {
    reader: Option<Reader>,
    buffered: Option<(ColumnDataCollection, ColumnDataScanState)>,
}

impl Cursor {
    pub(super) fn new(rows: RowStream, read_as: ReadAs<'_>, client: &Arc<FunctionClient>) -> Self {
        let columns = read_as.columns;
        let format = if read_as.text {
            Format::Text(columns.iter().map(|(_, postgres)| postgres.clone()).collect())
        } else {
            let decoder = |(ty, postgres): &ReadColumn| Decoder::new(ty, postgres, read_as.nan_as_null);
            Format::Binary(columns.iter().map(decoder).collect())
        };
        Self {
            reader: Some(Reader {
                rows,
                types: columns.iter().map(|(ty, _)| ty.clone()).collect(),
                format,
                client: client.clone(),
            }),
            buffered: None,
        }
    }

    pub(super) fn next(&mut self) -> Result<Option<DataChunk>> {
        if let Some((collection, state)) = &mut self.buffered {
            let chunk = collection.scan(state)?;
            if chunk.is_none() {
                self.buffered = None;
            }
            return Ok(chunk);
        }
        let Some(reader) = &mut self.reader else {
            return Ok(None);
        };
        let chunk = reader.next()?;
        if chunk.is_none() {
            self.reader = None;
        }
        Ok(chunk)
    }

    /// Reads the remaining rows into the memory of the engine.
    pub(super) fn materialize(&mut self, buffers: &BufferManager) -> Result<()> {
        let Some(mut reader) = self.reader.take() else {
            return Ok(());
        };
        let mut collection =
            ColumnDataCollection::new(buffers.clone(), reader.types.clone(), MemoryTag::ColumnData)?;
        let mut append = ColumnDataAppendState::default();
        while let Some(chunk) = reader.next()? {
            collection.append(&mut append, &chunk)?;
        }
        let state = collection.initialize_scan();
        self.buffered = Some((collection, state));
        Ok(())
    }

    pub(super) fn close(&mut self) {
        self.reader = None;
        self.buffered = None;
    }
}
