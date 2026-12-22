//! Avro object container files: the header, and the data blocks one after the other.

use std::ops::Range;
use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_function::caching_file_system::{CachedRead, CachingFileHandle};
use roastedduck_function::external_file_cache::CacheValidationMode;
use roastedduck_function::file_system;

use super::codec::Codec;
use super::decode::{Input, prefixed};
use super::schema::Document;

pub(super) const MAGIC: &[u8; 4] = b"Obj\x01";
pub(super) const SYNC_SIZE: usize = 16;
/// Files up to this size are read at once.
const WINDOW: u64 = 4 << 20;
/// What is read first of a larger file.
const FIRST_READ: u64 = 256 << 10;
/// What is read at once when only the blocks' headers are needed.
const ROWS_WINDOW: u64 = 64 << 10;
/// The bytes before a block: its number of rows and its size.
const BLOCK_HEADER: u64 = 20;

/// A part of a file in memory.
#[derive(Clone, Debug)]
struct Window {
    bytes: Arc<CachedRead>,
    start: u64,
}

impl Window {
    fn slice(&self, range: Range<u64>) -> Option<&[u8]> {
        let start = usize::try_from(range.start.checked_sub(self.start)?).ok()?;
        let end = usize::try_from(range.end.checked_sub(self.start)?).ok()?;
        self.bytes.bytes().get(start..end)
    }
}

/// An open file, after its header is read.
#[derive(Debug)]
pub(super) struct AvroFile {
    handle: CachingFileHandle,
    pub size: u64,
    pub schema: Document,
    /// The metadata of the header in the order of the file.
    pub metadata: Vec<(Vec<u8>, Vec<u8>)>,
    codec: Codec,
    sync: [u8; SYNC_SIZE],
    /// The start of the first block.
    data_offset: u64,
    first: Window,
}

/// The compressed rows of a block.
#[derive(Debug)]
pub(super) struct Block {
    pub rows: u64,
    window: Window,
    range: Range<u64>,
}

impl Block {
    pub(super) fn bytes(&self) -> &[u8] {
        self.window.slice(self.range.clone()).unwrap_or_default()
    }
}

/// The position after the blocks of a file that were taken.
#[derive(Debug)]
pub(super) struct BlockCursor {
    position: u64,
    window: Window,
    /// Whether only the number of rows of the blocks is needed.
    rows_only: bool,
}

struct Header {
    metadata: Vec<(Vec<u8>, Vec<u8>)>,
    sync: [u8; SYNC_SIZE],
    length: usize,
}

/// `file_read_header`. A duplicate key replaces the earlier value.
fn read_header(input: &mut Input<'_>) -> Result<Header> {
    if !input.take(MAGIC.len()).is_ok_and(|magic| magic == MAGIC) {
        return Err(Error::invalid_input("Incorrect Avro container file magic number"));
    }
    let mut metadata: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    input
        .blocks("map", |input| {
            let key = input
                .bytes()
                .map_err(|error| prefixed("Cannot read map key: ", error))?;
            let value = input
                .bytes()
                .map_err(|error| prefixed("Cannot read bytes value: ", error))?;
            match metadata.iter_mut().find(|(other, _)| other == key) {
                Some((_, other)) => *other = value.to_vec(),
                None => metadata.push((key.to_vec(), value.to_vec())),
            }
            Ok(())
        })
        .map_err(|error| *prefixed("Cannot read file header: ", error))?;
    let mut sync = [0; SYNC_SIZE];
    sync.copy_from_slice(input.take(SYNC_SIZE).map_err(|error| *error)?);
    Ok(Header {
        metadata,
        sync,
        length: input.position(),
    })
}

impl AvroFile {
    /// Opens `path`, whose cached data is validated as `validate` says, or else as the
    /// session's setting does.
    pub(super) fn open(path: &[u8], validate: Option<bool>) -> Result<Self> {
        file_system::verify_can_access_file(path)?;
        let client = file_system::opener();
        let validation = match validate {
            Some(true) => CacheValidationMode::ValidateAll,
            Some(false) => CacheValidationMode::NoValidation,
            None => CacheValidationMode::of_client(client.as_deref()),
        };
        let cache = client.as_ref().and_then(|client| client.external_file_cache());
        let handle = CachingFileHandle::open(cache, path, validation)?;
        let size = handle.file_size()?;
        let mut length = if size <= WINDOW { size } else { FIRST_READ };
        loop {
            let first = Window {
                bytes: Arc::new(handle.read(length, 0)?),
                start: 0,
            };
            let mut input = Input::new(first.bytes.bytes());
            match read_header(&mut input) {
                Ok(header) => return Self::new(handle, size, first, header),
                // The header goes on after the bytes read so far.
                Err(_) if length < size && input.ran_out() => {
                    length = length.saturating_mul(4).min(size);
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn new(handle: CachingFileHandle, size: u64, first: Window, header: Header) -> Result<Self> {
        let get = |name: &[u8]| {
            header
                .metadata
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_slice())
        };
        let codec = Codec::parse(get(b"avro.codec").unwrap_or(b"null"))
            .ok_or_else(|| Error::invalid_input("File header contains an unknown codec"))?;
        let schema = get(b"avro.schema")
            .ok_or_else(|| Error::invalid_input("File header doesn't contain a schema"))?;
        let schema = Document::parse(schema)
            .map_err(|error| *prefixed("Cannot parse file header: ", Box::new(error)))?;
        Ok(Self {
            handle,
            size,
            schema,
            codec,
            sync: header.sync,
            data_offset: header.length as u64,
            metadata: header.metadata,
            first,
        })
    }

    pub(super) fn codec(&self) -> Codec {
        self.codec
    }

    /// The start of the blocks, which come without their bytes if `rows_only`.
    pub(super) fn blocks(&self, rows_only: bool) -> BlockCursor {
        BlockCursor {
            position: self.data_offset,
            window: self.first.clone(),
            rows_only,
        }
    }

    /// The bytes of `range`, which is within the file, from the window of `cursor` or a new
    /// one that starts there.
    fn bytes<'a>(&self, cursor: &'a mut BlockCursor, range: Range<u64>) -> Result<&'a [u8]> {
        let window = &mut cursor.window;
        if window.slice(range.clone()).is_none() {
            let least = if cursor.rows_only { ROWS_WINDOW } else { WINDOW };
            let length = (range.end - range.start).max(least).min(self.size - range.start);
            *window = Window {
                bytes: Arc::new(self.handle.read(length, range.start)?),
                start: range.start,
            };
        }
        window
            .slice(range)
            .ok_or_else(|| Error::internal("Missing the bytes of an Avro block"))
    }

    /// The next block, or `None` at the end of the file (`file_index_memory_blocks`).
    pub(super) fn next_block(&self, cursor: &mut BlockCursor) -> Result<Option<Block>> {
        let start = cursor.position;
        if start >= self.size {
            return Ok(None);
        }
        let header = self.bytes(cursor, start..(start + BLOCK_HEADER).min(self.size))?;
        let mut input = Input::new(header);
        let rows = input
            .long()
            .map_err(|error| *prefixed("Cannot index file block count: ", error))?;
        let size = input
            .long()
            .map_err(|error| *prefixed("Cannot index file block size: ", error))?;
        let (Ok(rows @ 1..), Ok(size)) = (u64::try_from(rows), u64::try_from(size)) else {
            return Err(Error::invalid_input("Invalid Avro file block count or size"));
        };
        let data = start + input.position() as u64;
        if size > self.size - data {
            return Err(Error::invalid_input("Avro file block exceeds memory buffer"));
        }
        let end = data + size;
        if self.size - end < SYNC_SIZE as u64 {
            return Err(Error::invalid_input(format!(
                "Cannot index file block sync: Cannot read {SYNC_SIZE} bytes from memory buffer"
            )));
        }
        let next = end + SYNC_SIZE as u64;
        let needed = if cursor.rows_only { end..next } else { data..next };
        let bytes = self.bytes(cursor, needed)?;
        if !bytes.ends_with(&self.sync) {
            return Err(Error::invalid_input("Incorrect sync bytes"));
        }
        cursor.position = next;
        Ok(Some(Block {
            rows,
            window: cursor.window.clone(),
            range: data..end,
        }))
    }
}
