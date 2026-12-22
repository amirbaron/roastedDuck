//! Batches of chunks as they go over the wire (`QuackChunkPayloadWriter`).
//!
//! The threads that produce rows serialize them right into the body of the message that will
//! carry them. That message's header has the number of the batch, which is not known until
//! the batch's turn comes, so a payload keeps room in front of the chunks to write it later
//! without moving them.

use roastedduck_common::Result;
use roastedduck_serde::Deserializer;
use roastedduck_serde::binary::{BinaryDeserializer, BinarySerializer};
use roastedduck_storage::checkpoint::vector_serde::{
    VectorCompression, deserialize_chunk_of, serialize_chunk,
};
use roastedduck_types::{DataChunk, STANDARD_VECTOR_SIZE};

use crate::message::{MessageBytes, serialization_options};

/// The room for a header (`QUACK_PAYLOAD_HEADER_BYTES`).
const HEADER_ROOM: usize = 256;

/// The capacity a payload starts with, if nothing is known about its size.
const INITIAL_CAPACITY: usize = 65536;

/// Serializes the chunks of one batch.
#[derive(Debug)]
pub struct PayloadWriter {
    serializer: BinarySerializer,
    chunk_ends: Vec<usize>,
    rows: u64,
}

impl PayloadWriter {
    /// `size_hint` is the size of the batch before, which this one is likely to have too.
    pub fn new(size_hint: usize) -> Result<Self> {
        let mut buffer = Vec::with_capacity(size_hint.next_power_of_two().max(INITIAL_CAPACITY));
        buffer.resize(HEADER_ROOM, 0);
        Ok(Self {
            serializer: BinarySerializer::append_to(buffer, serialization_options()?),
            chunk_ends: Vec::new(),
            rows: 0,
        })
    }

    pub fn append(&mut self, chunk: &DataChunk) -> Result<()> {
        self.serializer.begin();
        serialize_chunk(&mut self.serializer, chunk, VectorCompression::Compressed)?;
        self.serializer.end();
        self.chunk_ends.push(self.serializer.bytes().len());
        self.rows += chunk.len() as u64;
        Ok(())
    }

    /// The bytes of the chunks so far.
    pub fn size(&self) -> usize {
        self.serializer.bytes().len() - HEADER_ROOM
    }

    /// The memory the payload holds.
    pub fn allocated(&self) -> usize {
        self.serializer.capacity()
    }

    pub fn finish(self) -> ChunkPayload {
        ChunkPayload {
            buffer: self.serializer.into_bytes(),
            chunk_ends: self.chunk_ends,
            rows: self.rows,
        }
    }
}

/// The serialized chunks of one batch.
#[derive(Debug)]
pub struct ChunkPayload {
    /// Room for a header, then the chunks.
    buffer: Vec<u8>,
    /// Where each chunk ends in `buffer`.
    chunk_ends: Vec<usize>,
    rows: u64,
}

impl ChunkPayload {
    pub fn chunk_count(&self) -> u64 {
        self.chunk_ends.len() as u64
    }

    pub const fn rows(&self) -> u64 {
        self.rows
    }

    /// The bytes of the chunks.
    pub fn size(&self) -> usize {
        self.buffer.len() - HEADER_ROOM
    }

    /// The bytes of each chunk.
    pub fn chunks(&self) -> impl Iterator<Item = &[u8]> {
        let starts = std::iter::once(HEADER_ROOM).chain(self.chunk_ends.iter().copied());
        starts
            .zip(&self.chunk_ends)
            .map(|(start, &end)| &self.buffer[start..end])
    }

    /// The message that starts with `header` and ends with the chunks (`QuackPrependHeader`).
    pub(crate) fn with_header(mut self, header: &[u8]) -> MessageBytes {
        let start = match HEADER_ROOM.checked_sub(header.len()) {
            Some(start) => {
                self.buffer[start..HEADER_ROOM].copy_from_slice(header);
                start
            }
            None => {
                self.buffer.splice(..HEADER_ROOM, header.iter().copied());
                0
            }
        };
        MessageBytes {
            buffer: self.buffer,
            start,
        }
    }
}

/// Reads one chunk. No engine sends one of more rows than a vector has, and a longer one
/// would not fit the operators that get it.
pub(crate) fn read_chunk(deserializer: &mut dyn Deserializer) -> Result<DataChunk> {
    deserialize_chunk_of(deserializer, STANDARD_VECTOR_SIZE)
}

/// Reads the chunks behind a message (`DecodeQuackChunkBlob`).
pub(crate) fn read_chunks(deserializer: &mut BinaryDeserializer<'_>, count: u64) -> Result<Vec<DataChunk>> {
    // The count is only what the message claims: too high a one fails at the end of the bytes.
    let mut chunks = Vec::with_capacity(count.min(1024) as usize);
    for _ in 0..count {
        deserializer.begin()?;
        chunks.push(read_chunk(deserializer)?);
        deserializer.end()?;
    }
    Ok(chunks)
}
