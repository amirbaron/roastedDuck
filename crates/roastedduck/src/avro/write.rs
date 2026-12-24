//! `COPY ... TO` an Avro file.

use std::any::Any;
use std::io::{BufWriter, Write as _};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use roastedduck_common::{ByteString, Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use roastedduck_function::copy::{
    CopyFunctionBindInput, CopyFunctionExecutionMode, CopyFunctionFileStatistics, CopyGlobalState,
};
use roastedduck_function::registered_files::{Output, callback_error};
use roastedduck_function::{CopyFunction, FunctionData};
use roastedduck_planner::ClientContext;
use roastedduck_types::{DataChunk, LogicalType};

use super::codec::Codec;
use super::copy_options::Options;
use super::encode::{Rows, encode, write_bytes, write_long};
use super::file::{MAGIC, SYNC_SIZE};
use super::schema::{Document, NamedType, invalid_identifier, is_identifier};

/// What the files of a statement have in common.
#[derive(Debug)]
struct WriteData {
    schema: Document,
    metadata: Vec<(ByteString, ByteString)>,
    codec: ByteString,
}

impl FunctionData for WriteData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl WriteData {
    /// The start of a file, up to its sync marker (`file_write_header`).
    fn header(&self) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        write_long(self.metadata.len() as i64 + 2, &mut out);
        let schema = self.schema.to_json();
        let entries = [
            ("avro.codec", self.codec.as_bytes()),
            ("avro.schema", schema.as_bytes()),
        ];
        for (key, value) in entries {
            write_bytes(key.as_bytes(), &mut out);
            write_bytes(value, &mut out);
        }
        for (key, value) in &self.metadata {
            write_bytes(key, &mut out);
            write_bytes(value, &mut out);
        }
        out.push(0);
        out
    }
}

fn bind(
    input: &CopyFunctionBindInput<'_>,
    names: &[ByteString],
    types: &[LogicalType],
) -> Result<Arc<dyn FunctionData>> {
    let context = input
        .binder
        .and_then(|binder| binder.downcast_ref::<ClientContext>())
        .ok_or_else(|| Error::internal("Avro COPY bound without a client context"))?;
    let mut options = Options::new(input.options);
    let metadata = options.metadata()?;
    let schema = options.schema(&context.casts, names, types)?;
    let codec = options.codec()?;
    options.verify()?;
    // The names of fields are only checked when Avro reads the schema.
    let valid = schema.named.iter().all(|named| {
        let fields = match &named.ty {
            NamedType::Record(fields) => fields.as_slice(),
            _ => &[],
        };
        is_identifier(named.name.as_bytes())
            && fields.iter().all(|field| is_identifier(field.name.as_bytes()))
    });
    if !valid {
        return Err(invalid_identifier());
    }
    Ok(Arc::new(WriteData {
        schema,
        metadata,
        codec,
    }))
}

/// A file being written.
#[derive(Debug)]
struct File {
    output: BufWriter<Output>,
    sync: [u8; SYNC_SIZE],
    size: u64,
    rows: u64,
    /// Rows for which a block is not full yet.
    pending: Rows,
}

#[derive(Debug)]
struct Writer {
    codec: Codec,
    file: Mutex<File>,
}

/// A compressed block.
struct Block {
    rows: u64,
    data: Vec<u8>,
}

fn io_error(error: std::io::Error) -> Error {
    callback_error(&error).unwrap_or_else(|| Error::new(ErrorKind::Io, error.to_string()))
}

impl File {
    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.output.write_all(bytes).map_err(io_error)?;
        self.size += bytes.len() as u64;
        Ok(())
    }

    fn write_block(&mut self, block: &Block) -> Result<()> {
        let mut header = Vec::with_capacity(20);
        write_long(block.rows as i64, &mut header);
        write_long(block.data.len() as i64, &mut header);
        self.write(&header)?;
        self.write(&block.data)?;
        self.write(&{ self.sync })?;
        self.rows += block.rows;
        Ok(())
    }
}

impl Writer {
    fn create(data: &WriteData, path: &[u8]) -> Result<Self> {
        let codec = Codec::parse(&data.codec).ok_or_else(|| {
            Error::invalid_input(roastedduck_common::byte_format!("Unknown codec {}", data.codec))
        })?;
        let mut sync = [0; SYNC_SIZE];
        roastedduck_crypto::generate_random_data(&mut sync)?;
        let mut file = File {
            output: BufWriter::new(Output::create(path, None)?),
            sync,
            size: 0,
            rows: 0,
            pending: Rows::default(),
        };
        file.write(&data.header())?;
        file.write(&sync)?;
        Ok(Self {
            codec,
            file: Mutex::new(file),
        })
    }

    fn file(&self) -> MutexGuard<'_, File> {
        self.file.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn compress(&self, rows: Rows) -> Result<Block> {
        Ok(Block {
            rows: rows.count,
            data: if self.codec == Codec::Null {
                rows.data
            } else {
                self.codec.compress(&rows.data)?.into_owned()
            },
        })
    }

    /// Writes the rows of a chunk, small chunks with later ones in a block.
    fn sink(&self, data: &WriteData, chunk: &DataChunk) -> Result<()> {
        for rows in encode(&data.schema, chunk)? {
            let mut file = self.file();
            if file.pending.count == 0 {
                file.pending = rows;
            } else {
                file.pending.count += rows.count;
                file.pending.data.extend_from_slice(&rows.data);
            }
            if file.pending.count < STANDARD_VECTOR_SIZE as u64 {
                continue;
            }
            // Other threads may write while this one compresses.
            let rows = std::mem::take(&mut file.pending);
            drop(file);
            let block = self.compress(rows)?;
            self.file().write_block(&block)?;
        }
        Ok(())
    }

    fn close(&self) -> Result<()> {
        let mut file = self.file();
        let rows = std::mem::take(&mut file.pending);
        if rows.count > 0 {
            let block = self.compress(rows)?;
            file.write_block(&block)?;
        }
        file.output.flush().map_err(io_error)?;
        file.output.get_mut().close().map_err(io_error)
    }
}

fn write_data(data: &dyn FunctionData) -> Result<&WriteData> {
    data.as_any()
        .downcast_ref::<WriteData>()
        .ok_or_else(|| Error::internal("Avro COPY without bind data"))
}

fn writer(state: &CopyGlobalState) -> Result<&Writer> {
    state
        .downcast_ref::<Writer>()
        .ok_or_else(|| Error::internal("Avro COPY without its file"))
}

pub(super) fn copy_function() -> CopyFunction {
    let mut function = CopyFunction::new("avro");
    function.extension = "avro".into();
    function.copy_to_bind = Some(Arc::new(|input, names, types| bind(input, names, types)));
    function.copy_to_initialize_global = Some(Arc::new(|data, path| {
        Ok(Box::new(Writer::create(write_data(data)?, path)?) as CopyGlobalState)
    }));
    function.copy_to_sink = Some(Arc::new(|data, state, chunk| {
        writer(state)?.sink(write_data(data)?, chunk)
    }));
    function.copy_to_finalize = Some(Arc::new(|_, state| writer(state)?.close()));
    function.execution_mode = Some(Arc::new(|_, ordered, batches| match (ordered, batches) {
        (false, _) => CopyFunctionExecutionMode::ParallelCopyToFile,
        (true, true) => CopyFunctionExecutionMode::BatchCopyToFile,
        (true, false) => CopyFunctionExecutionMode::RegularCopyToFile,
    }));
    function.prepare_batch = Some(Arc::new(|data, state, batch| {
        let (data, writer) = (write_data(data)?, writer(state)?);
        let mut blocks = Vec::new();
        batch.scan(None, &mut |chunk| {
            for rows in encode(&data.schema, chunk)? {
                blocks.push(writer.compress(rows)?);
            }
            Ok(())
        })?;
        Ok(Box::new(blocks))
    }));
    function.flush_batch = Some(Arc::new(|_, state, batch| {
        let blocks = batch
            .downcast::<Vec<Block>>()
            .map_err(|_| Error::internal("Avro COPY with a batch of another format"))?;
        let mut file = writer(state)?.file();
        blocks.iter().try_for_each(|block| file.write_block(block))
    }));
    function.copy_to_get_written_statistics = Some(Arc::new(|_, state| {
        let file = writer(state)?.file();
        Ok(CopyFunctionFileStatistics {
            row_count: file.rows,
            file_size_bytes: file.size,
            ..CopyFunctionFileStatistics::default()
        })
    }));
    function
}
