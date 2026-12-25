//! Reading CSV files into buffers (DuckDB's `csv_file_handle`, `csv_encoder`, `csv_buffer`
//! and `csv_buffer_manager`): the file is decompressed and transcoded to UTF-8 and read in
//! buffers of `buffer_size` bytes, which scanners share.

use std::collections::HashSet;
use std::io::{BufReader, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use roastedduck_common::{Error, ErrorKind, Result};

use crate::options::{CsvReaderOptions, FileCompressionType};
use crate::stored_file::{StoredFile, StoredStream};

/// A UTF-16 / Latin-1 to UTF-8 transcoder over a byte stream (DuckDB's `CSVEncoder` with
/// `DecodeUTF16ToUTF8` / `DecodeLatin1ToUTF8`).
struct Transcoder<R> {
    inner: R,
    utf16: bool,
    pending: Vec<u8>,
    pending_pos: usize,
    /// A partial UTF-16 code unit or a high surrogate and up to one byte
    /// of its low surrogate. Never decode that prefix as an isolated value.
    carry: [u8; 3],
    carry_len: usize,
}

impl<R: Read> Transcoder<R> {
    fn new(inner: R, utf16: bool) -> Self {
        Self {
            inner,
            utf16,
            pending: Vec::new(),
            pending_pos: 0,
            carry: [0; 3],
            carry_len: 0,
        }
    }

    fn decode_utf16(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let mut end = bytes.len() & !1;
        if end >= 2 && matches!(bytes[end - 1], 0xD8..=0xDB) {
            end -= 2;
        }
        self.carry_len = bytes.len() - end;
        self.carry[..self.carry_len].copy_from_slice(&bytes[end..]);
        let units = bytes[..end]
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes);
        for scalar in char::decode_utf16(units) {
            let ch = scalar.map_err(|_| std::io::Error::other("File is not utf-16 encoded"))?;
            self.pending
                .extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
        }
        Ok(())
    }

    fn fill(&mut self) -> std::io::Result<bool> {
        let mut raw = vec![0u8; 64 * 1024];
        self.pending.clear();
        self.pending_pos = 0;
        while self.pending.is_empty() {
            let start = self.carry_len;
            raw[..start].copy_from_slice(&self.carry[..start]);
            let read = self.inner.read(&mut raw[start..])?;
            if read == 0 {
                if start != 0 {
                    return Err(std::io::Error::other("File is not utf-16 encoded"));
                }
                return Ok(false);
            }
            let total = start + read;
            if self.utf16 {
                self.decode_utf16(&raw[..total])?;
            } else {
                for &ch in &raw[..total] {
                    if ch > 0x7F && ch <= 0x9F {
                        return Err(std::io::Error::other("File is not latin-1 encoded"));
                    }
                    if ch <= 0x7F {
                        self.pending.push(ch);
                    } else {
                        self.pending.push(0xC2 + u8::from(ch > 0xBF));
                        self.pending.push((ch & 0x3F) + 0x80);
                    }
                }
            }
        }
        Ok(true)
    }
}

impl<R: Read> Read for Transcoder<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() || (self.pending_pos >= self.pending.len() && !self.fill()?) {
            return Ok(0);
        }
        let available = &self.pending[self.pending_pos..];
        let count = available.len().min(buf.len());
        buf[..count].copy_from_slice(&available[..count]);
        self.pending_pos += count;
        Ok(count)
    }
}

/// An open CSV file (DuckDB's `CSVFileHandle`).
pub struct CsvFileHandle {
    path: roastedduck_common::ByteString,
    compression: FileCompressionType,
    encoding: String,
    file: Arc<StoredFile>,
    /// The text of a file that must be decompressed, decoded or read in order. `None` if
    /// every byte of the text is at a known place in the file.
    stream: Option<Box<dyn Read + Send>>,
    read_position: u64,
    finished: bool,
}

impl std::fmt::Debug for CsvFileHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CsvFileHandle")
            .field("path", &self.path)
            .field("compression", &self.compression)
            .finish_non_exhaustive()
    }
}

/// Adds the bytes read from a stored file, before they are decompressed or decoded, to a
/// counter shared with the scan (`TakeStoredBytesRead` of the file handles).
#[derive(Debug)]
pub struct CountingReader<R> {
    file: R,
    stored_bytes: Arc<AtomicU64>,
}

impl<R> CountingReader<R> {
    pub fn new(file: R, stored_bytes: Arc<AtomicU64>) -> Self {
        Self { file, stored_bytes }
    }
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.file.read(buffer)?;
        self.stored_bytes.fetch_add(read as u64, Ordering::Relaxed);
        Ok(read)
    }
}

/// The error of a file that cannot be opened (DuckDB's `LocalFileSystem::OpenFile`).
pub fn open_error(path: &[u8], error: &std::io::Error) -> Error {
    let reason = match error.kind() {
        std::io::ErrorKind::NotFound => "No such file or directory".to_owned(),
        std::io::ErrorKind::PermissionDenied => "Permission denied".to_owned(),
        _ if error.raw_os_error() == Some(21) => "Is a directory".to_owned(),
        _ => error.to_string(),
    };
    Error::new_bytes(
        ErrorKind::Io,
        roastedduck_common::byte_format!("Cannot open file \"{path}\": {reason}"),
    )
}

/// The error of a file that turns out to be a directory.
pub(crate) fn is_a_directory(path: &[u8]) -> Error {
    Error::new_bytes(
        ErrorKind::Io,
        roastedduck_common::byte_format!("Could not read from file \"{path}\": Is a directory"),
    )
}

fn io_error(error: &std::io::Error) -> Error {
    if let Some(cause) = roastedduck_function::registered_files::callback_error(error) {
        return cause;
    }
    let message = error.to_string();
    if message.starts_with("File is not") {
        return Error::invalid_input(message);
    }
    Error::new(ErrorKind::Io, message)
}

/// The encodings the reader supports (`EncodingFunctionSet::Initialize`).
const ENCODINGS: [&str; 3] = ["utf-8", "latin-1", "utf-16"];

impl CsvFileHandle {
    /// `CSVFileHandle::OpenFile`.
    pub fn open(path: &[u8], options: &CsvReaderOptions) -> Result<Self> {
        let encoding = options.encoding.to_lowercase();
        if !ENCODINGS.contains(&encoding.as_str()) {
            let mut error = roastedduck_common::byte_format!(
                "The CSV Reader does not support the encoding: \"{}\"\nIt is possible that the encoding exists in the encodings extension. You can try \"INSTALL encodings; LOAD encodings\"\nThe currently supported encodings are: \n",
                options.encoding
            );
            for name in ENCODINGS {
                error += "*  ";
                error += name;
                error += "\n";
            }
            return Err(Error::invalid_input(error));
        }
        roastedduck_function::file_system::verify_can_access_file(path)?;
        let compression = options.compression.for_open(path, false)?;
        let mut handle = Self {
            path: path.into(),
            compression,
            encoding,
            file: Arc::new(StoredFile::open(path)?),
            stream: None,
            read_position: 0,
            finished: false,
        };
        handle.start()?;
        Ok(handle)
    }

    /// Starts reading at the start of the file.
    fn start(&mut self) -> Result<()> {
        self.read_position = 0;
        self.finished = false;
        self.stream = None;
        let plain = self.compression == FileCompressionType::Uncompressed && self.encoding == "utf-8";
        if plain && self.file.can_seek() {
            return Ok(());
        }
        let file = StoredStream::new(Arc::clone(&self.file));
        // CSV buffers already batch plain UTF-8 reads.
        let raw: Box<dyn Read + Send> = if plain {
            Box::new(file)
        } else {
            let mut buffered = BufReader::with_capacity(1 << 16, file);
            if self.compression == FileCompressionType::Gzip {
                verify_gzip_header(&mut buffered, &self.path)?;
            }
            Box::new(buffered)
        };
        let decompressed: Box<dyn Read + Send> = match self.compression {
            FileCompressionType::Gzip => Box::new(crate::gzip::Members::new(raw)),
            FileCompressionType::Zstd => Box::new(roastedduck_zstd::StreamDecoder::new(raw)),
            _ => raw,
        };
        self.stream = Some(match self.encoding.as_str() {
            "utf-16" => Box::new(Transcoder::new(decompressed, true)),
            "latin-1" => Box::new(Transcoder::new(decompressed, false)),
            _ => decompressed,
        });
        Ok(())
    }

    pub fn path(&self) -> &[u8] {
        &self.path
    }

    pub fn file_size(&self) -> u64 {
        self.file.size()
    }

    pub fn can_seek(&self) -> bool {
        self.file.can_seek() && self.compression == FileCompressionType::Uncompressed
    }

    fn is_pipe(&self) -> bool {
        !self.file.can_seek()
    }

    pub fn compression(&self) -> FileCompressionType {
        self.compression.clone()
    }

    pub fn encoding(&self) -> &str {
        &self.encoding
    }

    pub fn finished_reading(&self) -> bool {
        self.finished
    }

    /// `Read`: up to `buffer.len()` bytes; 0 at the end of the file.
    pub fn read(&mut self, buffer: &mut [u8]) -> Result<usize> {
        let read = if let Some(stream) = &mut self.stream {
            uninterrupted(|| stream.read(buffer))?
        } else {
            // The file may have grown since it was opened, for instance because it is
            // the log these reads are written to.
            let left = self.file.size().saturating_sub(self.read_position);
            let length = left.min(buffer.len() as u64) as usize;
            if length == 0 {
                0
            } else {
                uninterrupted(|| self.file.read_at(&mut buffer[..length], self.read_position))?
            }
        };
        self.read_position += read as u64;
        self.finished |= read == 0;
        Ok(read)
    }

    /// Reads the file from the start again (`Reset`).
    fn reset(&mut self) -> Result<()> {
        self.file.unread_count.store(0, Ordering::Relaxed);
        self.start()
    }
}

fn uninterrupted(mut read: impl FnMut() -> std::io::Result<usize>) -> Result<usize> {
    loop {
        match read() {
            Ok(read) => return Ok(read),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(io_error(&error)),
        }
    }
}

/// One buffer of a CSV file (DuckDB's `CSVBuffer`).
#[derive(Debug)]
pub struct CsvBuffer {
    data: Vec<u8>,
    requested_size: u64,
    last_buffer: std::sync::atomic::AtomicBool,
    buffer_idx: u64,
}

impl CsvBuffer {
    /// Reads the next `buffer_size` bytes of the file (`Load`).
    fn read(file_handle: &mut CsvFileHandle, buffer_size: u64, buffer_idx: u64) -> Result<Self> {
        let mut data = vec![0u8; buffer_size as usize];
        let mut actual = file_handle.read(&mut data)?;
        while actual < data.len() && !file_handle.finished_reading() {
            actual += file_handle.read(&mut data[actual..])?;
        }
        data.truncate(actual);
        data.shrink_to_fit();
        Ok(Self {
            data,
            requested_size: buffer_size,
            last_buffer: std::sync::atomic::AtomicBool::new(file_handle.finished_reading()),
            buffer_idx,
        })
    }

    fn is_last(&self) -> bool {
        self.last_buffer.load(Ordering::Acquire)
    }

    /// `Pin`: a handle that remembers whether this was the last buffer when pinned.
    fn pin(self: &Arc<Self>) -> CsvBufferHandle {
        Arc::new(PinnedBuffer {
            is_last_buffer: self.is_last(),
            buffer: Arc::clone(self),
        })
    }
}

/// A pinned buffer (DuckDB's `CSVBufferHandle`).
#[derive(Debug)]
pub struct PinnedBuffer {
    buffer: Arc<CsvBuffer>,
    pub is_last_buffer: bool,
}

impl PinnedBuffer {
    /// The bytes read.
    pub fn data(&self) -> &[u8] {
        &self.buffer.data
    }

    /// `actual_size`.
    pub fn actual_size(&self) -> u64 {
        self.buffer.data.len() as u64
    }

    /// `requested_size`.
    pub fn requested_size(&self) -> u64 {
        self.buffer.requested_size
    }

    pub fn buffer_idx(&self) -> u64 {
        self.buffer.buffer_idx
    }
}

/// A pinned buffer shared by a scanner and its results.
pub type CsvBufferHandle = Arc<PinnedBuffer>;

/// The buffers of a file whose text comes in order (`CSVSequentialBufferManager`).
#[derive(Debug)]
struct SequentialBuffers {
    file_handle: CsvFileHandle,
    cached_buffers: Vec<Option<Arc<CsvBuffer>>>,
    /// Whether the last cached buffer is the last of the file.
    last_buffer_is_last: bool,
    done: bool,
    reset_when_possible: HashSet<u64>,
}

impl SequentialBuffers {
    /// `Initialize`: reads the first buffer.
    fn initialize(&mut self, buffer_size: u64) -> Result<()> {
        if self.cached_buffers.is_empty() {
            let buffer = CsvBuffer::read(&mut self.file_handle, buffer_size, 0)?;
            self.last_buffer_is_last = buffer.is_last();
            self.cached_buffers.push(Some(Arc::new(buffer)));
        }
        Ok(())
    }

    /// `ReadNextAndCacheIt`.
    fn read_next_and_cache_it(&mut self, buffer_size: u64) -> Result<bool> {
        if self.last_buffer_is_last {
            return Ok(false);
        }
        let next_idx = self.cached_buffers.len() as u64;
        let buffer = CsvBuffer::read(&mut self.file_handle, buffer_size, next_idx)?;
        if buffer.data.is_empty() {
            self.last_buffer_is_last = true;
            // The previous buffer becomes the last one.
            if let Some(Some(previous)) = self.cached_buffers.last() {
                previous.last_buffer.store(true, Ordering::Release);
            }
            return Ok(false);
        }
        self.last_buffer_is_last = buffer.is_last();
        self.cached_buffers.push(Some(Arc::new(buffer)));
        Ok(true)
    }

    fn get(&mut self, pos: u64, buffer_size: u64) -> Result<Option<CsvBufferHandle>> {
        if pos == 0 && self.done && self.cached_buffers.is_empty() {
            self.done = false;
            self.file_handle.reset()?;
            self.last_buffer_is_last = false;
            self.initialize(buffer_size)?;
        }
        while pos as usize >= self.cached_buffers.len() {
            if self.done {
                return Ok(None);
            }
            if !self.read_next_and_cache_it(buffer_size)? {
                self.done = true;
            }
        }
        match &self.cached_buffers[pos as usize] {
            Some(buffer) => Ok(Some(buffer.pin())),
            None => Err(Error::internal("CSV buffer was released before it was scanned")),
        }
    }

    fn release(&mut self, buffer_idx: u64) {
        let index = buffer_idx as usize;
        if index >= self.cached_buffers.len() {
            return;
        }
        let first = buffer_idx == 0 && self.cached_buffers.len() > 1;
        if !first && (buffer_idx == 0 || self.cached_buffers[index - 1].is_some()) {
            self.reset_when_possible.insert(buffer_idx);
            return;
        }
        if !first
            && self.cached_buffers[index]
                .as_ref()
                .is_some_and(|buffer| buffer.is_last())
        {
            self.cached_buffers.clear();
            self.reset_when_possible.clear();
            return;
        }
        self.cached_buffers[index] = None;
        let mut current = buffer_idx + 1;
        while self.reset_when_possible.remove(&current) {
            if let Some(slot) = self.cached_buffers.get_mut(current as usize) {
                *slot = None;
            }
            current += 1;
        }
    }

    /// `ResetBufferManager`. A pipe cannot be read again, so its buffers stay.
    fn restart(&mut self, buffer_size: u64) -> Result<()> {
        if self.file_handle.is_pipe() {
            return Ok(());
        }
        self.cached_buffers.clear();
        self.reset_when_possible.clear();
        self.file_handle.reset()?;
        self.last_buffer_is_last = false;
        self.done = false;
        self.initialize(buffer_size)
    }
}

/// The buffers of a file whose every buffer is a known range of the file
/// (`CSVRandomAccessBufferManager`). Threads read different buffers at the same time.
#[derive(Debug)]
struct RangeBuffers {
    file: Arc<StoredFile>,
    /// Each buffer while it is in memory; its lock is held while it is read.
    buffers: Vec<Mutex<Option<Arc<CsvBuffer>>>>,
    released: Mutex<Released>,
}

/// Which buffers every scanner is done with. The value at the end of a buffer goes on in
/// the next one, so a buffer is only dropped once all before it are.
#[derive(Debug, Default)]
struct Released {
    /// All buffers before this one are dropped.
    until: u64,
    waiting: HashSet<u64>,
}

impl RangeBuffers {
    fn new(file: Arc<StoredFile>, buffer_size: u64) -> Self {
        // An empty file has one empty buffer.
        let count = file.size().div_ceil(buffer_size).max(1);
        Self {
            file,
            buffers: (0..count).map(|_| Mutex::default()).collect(),
            released: Mutex::default(),
        }
    }

    fn count(&self) -> u64 {
        self.buffers.len() as u64
    }

    /// `KnownBufferSize`.
    fn size(&self, buffer_idx: u64, buffer_size: u64) -> u64 {
        let start = buffer_idx.saturating_mul(buffer_size);
        self.file.size().saturating_sub(start).min(buffer_size)
    }

    fn get(&self, path: &[u8], pos: u64, buffer_size: u64) -> Result<Option<CsvBufferHandle>> {
        let Some(slot) = self.buffers.get(pos as usize) else {
            return Ok(None);
        };
        let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(buffer) = &*slot {
            return Ok(Some(buffer.pin()));
        }
        let start = pos * buffer_size;
        let mut data = vec![0u8; self.size(pos, buffer_size) as usize];
        let mut filled = 0;
        while filled < data.len() {
            let read = uninterrupted(|| self.file.read_at(&mut data[filled..], start + filled as u64))?;
            if read == 0 {
                return Err(Error::new_bytes(
                    ErrorKind::Io,
                    roastedduck_common::byte_format!(
                        "Could not read enough bytes from file \"{path}\": attempted to read {} bytes from location {start}",
                        data.len()
                    ),
                ));
            }
            filled += read;
        }
        let buffer = Arc::new(CsvBuffer {
            data,
            requested_size: buffer_size,
            last_buffer: std::sync::atomic::AtomicBool::new(pos + 1 == self.count()),
            buffer_idx: pos,
        });
        *slot = Some(Arc::clone(&buffer));
        Ok(Some(buffer.pin()))
    }

    fn drop_buffer(&self, buffer_idx: u64) {
        if let Some(slot) = self.buffers.get(buffer_idx as usize) {
            *slot.lock().unwrap_or_else(PoisonError::into_inner) = None;
        }
    }

    fn release(&self, buffer_idx: u64) {
        let mut released = self.released.lock().unwrap_or_else(PoisonError::into_inner);
        if buffer_idx < released.until {
            self.drop_buffer(buffer_idx);
            return;
        }
        released.waiting.insert(buffer_idx);
        loop {
            let next = released.until;
            if !released.waiting.remove(&next) {
                break;
            }
            self.drop_buffer(next);
            released.until += 1;
        }
        if released.until == self.count() {
            // A recursive query reads the file again.
            *released = Released::default();
        }
    }
}

#[derive(Debug)]
enum Buffers {
    Sequential(Mutex<SequentialBuffers>),
    Ranges(RangeBuffers),
}

/// The buffers of one file (DuckDB's `CSVBufferManager`).
#[derive(Debug)]
pub struct CsvBufferManager {
    buffers: Buffers,
    file: Arc<StoredFile>,
    path: roastedduck_common::ByteString,
    compression: FileCompressionType,
    buffer_size: u64,
    pub skip_rows: u64,
    pub sniffing: Mutex<bool>,
}

impl CsvBufferManager {
    /// Opens `path` and reads its first buffer.
    pub fn new(options: &CsvReaderOptions, path: &[u8]) -> Result<Self> {
        let file_handle = CsvFileHandle::open(path, options)?;
        Self::with_handle(options, path, file_handle)
    }

    pub fn with_handle(options: &CsvReaderOptions, path: &[u8], file_handle: CsvFileHandle) -> Result<Self> {
        let buffer_size = options.buffer_size_option.value();
        let file = Arc::clone(&file_handle.file);
        let compression = file_handle.compression();
        let buffers = if file_handle.stream.is_none() {
            let buffers = RangeBuffers::new(Arc::clone(&file), buffer_size);
            buffers.get(path, 0, buffer_size)?;
            Buffers::Ranges(buffers)
        } else {
            let mut buffers = SequentialBuffers {
                file_handle,
                cached_buffers: Vec::new(),
                last_buffer_is_last: false,
                done: false,
                reset_when_possible: HashSet::new(),
            };
            buffers.initialize(buffer_size)?;
            Buffers::Sequential(Mutex::new(buffers))
        };
        Ok(Self {
            buffers,
            file,
            path: path.into(),
            compression,
            buffer_size,
            skip_rows: options.dialect_options.skip_rows.value(),
            sniffing: Mutex::new(false),
        })
    }

    /// `GetBuffer`: the buffer at `pos`, read if it is not in memory; `None` past the end.
    pub fn get_buffer(&self, pos: u64) -> Result<Option<CsvBufferHandle>> {
        match &self.buffers {
            Buffers::Sequential(buffers) => lock(buffers).get(pos, self.buffer_size),
            Buffers::Ranges(buffers) => buffers.get(&self.path, pos, self.buffer_size),
        }
    }

    /// The size of the buffer at `pos`, and whether it is the last one. Reads the buffer
    /// only if the file does not tell; `None` past the end.
    pub fn buffer_extent(&self, pos: u64) -> Result<Option<(u64, bool)>> {
        match &self.buffers {
            Buffers::Sequential(buffers) => Ok(lock(buffers)
                .get(pos, self.buffer_size)?
                .map(|buffer| (buffer.actual_size(), buffer.is_last_buffer))),
            Buffers::Ranges(buffers) => Ok((pos < buffers.count())
                .then(|| (buffers.size(pos, self.buffer_size), pos + 1 == buffers.count()))),
        }
    }

    /// `ResetBuffer`: releases a buffer once every scanner is past it.
    pub fn reset_buffer(&self, buffer_idx: u64) {
        match &self.buffers {
            Buffers::Sequential(buffers) => lock(buffers).release(buffer_idx),
            Buffers::Ranges(buffers) => buffers.release(buffer_idx),
        }
    }

    pub fn buffer_size(&self) -> u64 {
        self.buffer_size
    }

    /// `BufferCount`.
    pub fn buffer_count(&self) -> u64 {
        match &self.buffers {
            Buffers::Sequential(buffers) => lock(buffers).cached_buffers.len() as u64,
            Buffers::Ranges(buffers) => buffers.count(),
        }
    }

    /// `Done`: the extent of every buffer is known.
    pub fn done(&self) -> bool {
        match &self.buffers {
            Buffers::Sequential(buffers) => lock(buffers).done,
            Buffers::Ranges(_) => true,
        }
    }

    /// `ResetBufferManager`: restarts reading a file that is read in order (after
    /// sniffing).
    pub fn reset_buffer_manager(&self) -> Result<()> {
        match &self.buffers {
            Buffers::Sequential(buffers) => lock(buffers).restart(self.buffer_size),
            Buffers::Ranges(_) => Ok(()),
        }
    }

    pub fn file_path(&self) -> &[u8] {
        &self.path
    }

    /// The bytes read from the stored file since the last call (`TakeStoredBytesRead`);
    /// the first scan of the file also counts the buffers the sniffer read.
    pub fn take_stored_bytes(&self) -> u64 {
        self.file.unread_count.swap(0, Ordering::Relaxed)
    }

    pub fn file_size(&self) -> u64 {
        self.file.size()
    }

    /// A pipe has no reliable length. The file handle tracks uncompressed
    /// bytes including the initial sniff buffer, even across short reads.
    pub fn estimated_file_size(&self) -> u64 {
        match &self.buffers {
            Buffers::Sequential(buffers) if !self.file.can_seek() => {
                self.file.size().max(lock(buffers).file_handle.read_position)
            }
            _ => self.file.size(),
        }
    }

    pub fn compression(&self) -> FileCompressionType {
        self.compression.clone()
    }

    pub fn set_sniffing(&self, sniffing: bool) {
        *self.sniffing.lock().unwrap_or_else(PoisonError::into_inner) = sniffing;
    }
}

fn lock(buffers: &Mutex<SequentialBuffers>) -> MutexGuard<'_, SequentialBuffers> {
    buffers.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `GZipFileSystem::VerifyGZIPHeader`: checks the header of a GZIP file before it is
/// decompressed, without consuming it.
pub fn verify_gzip_header(reader: &mut impl std::io::BufRead, path: &[u8]) -> Result<()> {
    const GZIP_HEADER_MINSIZE: usize = 10;
    const GZIP_COMPRESSION_DEFLATE: u8 = 0x08;
    // ASCII, MULTIPART, COMMENT and ENCRYPT.
    const GZIP_FLAG_UNSUPPORTED: u8 = 0x1 | 0x2 | 0x10 | 0x20;
    let header = reader.fill_buf().map_err(|error| open_error(path, &error))?;
    let error = |message: &str| {
        Error::new_bytes(
            ErrorKind::Io,
            roastedduck_common::byte_format!("{message}: {path}"),
        )
    };
    if header.len() < GZIP_HEADER_MINSIZE || header[0] != 0x1F || header[1] != 0x8B {
        return Err(error("Input is not a GZIP stream"));
    }
    if header[2] != GZIP_COMPRESSION_DEFLATE {
        return Err(error("Unsupported GZIP compression method"));
    }
    if header[3] & GZIP_FLAG_UNSUPPORTED != 0 {
        return Err(error("Unsupported GZIP archive"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read};

    use super::Transcoder;

    #[test]
    fn utf16_short_reads_and_small_destinations() -> std::io::Result<()> {
        let text = "\u{feff}aé界😀\u{10000}\u{10ffff}z";
        let bytes: Vec<_> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        for split in 0..=bytes.len() {
            let (left, right) = bytes.split_at(split);
            for capacity in 1..=5 {
                let mut source = Transcoder::new(left.chain(right), true);
                assert_eq!(source.read(&mut [])?, 0);
                let mut result = Vec::new();
                let mut buffer = [0u8; 5];
                loop {
                    let count = source.read(&mut buffer[..capacity])?;
                    if count == 0 {
                        break;
                    }
                    result.extend_from_slice(&buffer[..count]);
                }
                assert_eq!(result, text.as_bytes(), "split={split}, capacity={capacity}");
            }
        }
        Ok(())
    }

    #[test]
    fn utf16_surrogate_at_raw_buffer_end() -> std::io::Result<()> {
        let text = "x".repeat(32767) + "😀a";
        let input: Vec<_> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut output = String::new();
        Transcoder::new(Cursor::new(input), true).read_to_string(&mut output)?;
        assert_eq!(output, text);
        Ok(())
    }

    #[test]
    fn utf16_malformed_at_every_split() {
        for input in [
            &[0x41][..],
            &[0x41, 0, 0x42],
            &[0, 0xd8],
            &[0, 0xd8, 0],
            &[0, 0xdc],
            &[0, 0xd8, 0, 0xd8],
            &[0, 0xd8, 0x41, 0],
        ] {
            for split in 0..=input.len() {
                let (left, right) = input.split_at(split);
                let mut source = Transcoder::new(left.chain(right), true);
                let result = source.read_to_end(&mut Vec::new());
                assert!(result.is_err(), "split={split}, input={input:?}");
            }
        }
    }
}
