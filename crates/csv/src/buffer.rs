//! Reading CSV files into buffers (DuckDB's `csv_file_handle`, `csv_encoder`, `csv_buffer`
//! and `csv_buffer_manager`): the file is decompressed and transcoded to UTF-8 and read in
//! buffers of `buffer_size` bytes, which scanners share.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use roastedduck_common::profiling::TrackedReader;
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::logging::FileSystemLogger;

use crate::options::{CsvReaderOptions, FileCompressionType};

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
    reader: Box<dyn Read + Send>,
    file_size: u64,
    read_position: u64,
    is_pipe: bool,
    finished: bool,
    can_seek: bool,
    /// The open remote file. `Reset` rewinds it instead of opening it again, so its
    /// read buffer keeps the size sequential reads grew it to.
    remote: Option<Arc<dyn roastedduck_function::registered_files::FileHandle>>,
    /// The bytes read from the stored file that no scan has counted yet.
    stored_bytes: Arc<AtomicU64>,
}

impl std::fmt::Debug for CsvFileHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CsvFileHandle")
            .field("path", &self.path)
            .field("compression", &self.compression)
            .finish_non_exhaustive()
    }
}

/// A local file whose reads go to the connection's `FileSystem` log (DuckDB's
/// `FileHandle` of the `LocalFileSystem`, which logs `OPEN`, every `READ` and `CLOSE`).
struct LoggedFile {
    file: File,
    logger: Option<FileSystemLogger>,
    /// Where the next read starts.
    position: u64,
}

impl Read for LoggedFile {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        roastedduck_function::debug_fs::delay().map_err(std::io::Error::other)?;
        let read = self.file.read(buffer)?;
        if let Some(logger) = &self.logger {
            logger.read(read as u64, self.position);
        }
        self.position += read as u64;
        Ok(read)
    }
}

impl Drop for LoggedFile {
    fn drop(&mut self) {
        if let Some(logger) = &self.logger {
            logger.close();
        }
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
        Self::open_with(path, options, None, Arc::default())
    }

    fn open_with(
        path: &[u8],
        options: &CsvReaderOptions,
        remote: Option<Arc<dyn roastedduck_function::registered_files::FileHandle>>,
        stored_bytes: Arc<AtomicU64>,
    ) -> Result<Self> {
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
        let mut kept = None;
        let (file, size, seekable): (Box<dyn Read + Send>, u64, bool) = if let Some(fs) =
            roastedduck_function::registered_files::lookup(path)
        {
            let handle = match remote {
                Some(handle) => handle,
                None => fs.open(path, false)?,
            };
            let size = handle.size()?;
            if fs.is_remote() {
                kept = Some(Arc::clone(&handle));
            }
            (
                Box::new(roastedduck_function::registered_files::Cursor::new(handle)),
                size,
                true,
            )
        } else if let Some(file) = roastedduck_function::object_store::lookup(path) {
            let size = file.bytes.len() as u64;
            (
                Box::new(std::io::Cursor::new(Arc::clone(&file.bytes))),
                size,
                true,
            )
        } else {
            roastedduck_function::debug_fs::delay()?;
            let file = File::open(roastedduck_function::file_system::local_reader_path(path)?)
                .map_err(|error| open_error(path, &error))?;
            let metadata = file.metadata().map_err(|error| open_error(path, &error))?;
            if metadata.is_dir() {
                return Err(Error::new_bytes(
                    ErrorKind::Io,
                    roastedduck_common::byte_format!("Could not read from file \"{path}\": Is a directory"),
                ));
            }
            (
                Box::new(LoggedFile {
                    file,
                    logger: FileSystemLogger::open(path),
                    position: 0,
                }),
                metadata.len(),
                metadata.is_file(),
            )
        };
        let file = CountingReader::new(TrackedReader(file), Arc::clone(&stored_bytes));
        // CSV buffers already batch plain UTF-8 reads. An additional BufReader
        // would read ahead across the original file-size boundary (notably when
        // reading a CSV log that grows as its own reads are logged).
        let raw: Box<dyn Read + Send> =
            if compression == FileCompressionType::Uncompressed && encoding == "utf-8" {
                Box::new(file)
            } else {
                let mut buffered = BufReader::with_capacity(1 << 16, file);
                if compression == FileCompressionType::Gzip {
                    verify_gzip_header(&mut buffered, path)?;
                }
                Box::new(buffered)
            };
        let decompressed: Box<dyn Read + Send> = match compression {
            FileCompressionType::Gzip => Box::new(crate::gzip::Members::new(raw)),
            FileCompressionType::Zstd => Box::new(roastedduck_zstd::StreamDecoder::new(raw)),
            _ => raw,
        };
        let reader: Box<dyn Read + Send> = match encoding.as_str() {
            "utf-16" => Box::new(Transcoder::new(decompressed, true)),
            "latin-1" => Box::new(Transcoder::new(decompressed, false)),
            _ => decompressed,
        };
        Ok(Self {
            path: path.into(),
            encoding,
            reader,
            file_size: size,
            read_position: 0,
            is_pipe: !seekable,
            finished: false,
            can_seek: seekable && compression == FileCompressionType::Uncompressed,
            compression,
            remote: kept,
            stored_bytes,
        })
    }

    pub fn path(&self) -> &[u8] {
        &self.path
    }

    pub fn file_size(&self) -> u64 {
        self.file_size
    }

    pub fn can_seek(&self) -> bool {
        self.can_seek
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
        let length = self
            .known_remaining()
            .map_or(buffer.len(), |left| left.min(buffer.len() as u64) as usize);
        // A seekable UTF-8 source has known ranges. Its final buffer
        // ends at the original file size, without a zero-length read.
        if self.known_remaining() == Some(0) {
            self.finished = true;
            return Ok(0);
        }
        let read = loop {
            match self.reader.read(&mut buffer[..length]) {
                Ok(read) => break read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(io_error(&error)),
            }
        };
        if !self.finished {
            self.read_position += read as u64;
            self.finished = read == 0;
        }
        Ok(read)
    }

    /// Compressed/transcoded streams and unknown-size pipes cannot use raw size.
    fn known_remaining(&self) -> Option<u64> {
        (self.can_seek && self.encoding == "utf-8").then(|| self.file_size.saturating_sub(self.read_position))
    }

    /// Reads the file from the start again (`Reset`).
    pub fn reset(&mut self, options: &CsvReaderOptions) -> Result<()> {
        self.stored_bytes.store(0, Ordering::Relaxed);
        let stored_bytes = Arc::clone(&self.stored_bytes);
        let mut reopened = Self::open_with(&self.path, options, self.remote.take(), stored_bytes)?;
        reopened.compression.clone_from(&self.compression);
        *self = reopened;
        Ok(())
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
    /// Reads the next `buffer_size` bytes of the file.
    fn read(file_handle: &mut CsvFileHandle, buffer_size: u64, buffer_idx: u64) -> Result<Self> {
        let capacity = file_handle
            .known_remaining()
            .map_or(buffer_size, |left| left.min(buffer_size));
        let mut data = vec![0u8; capacity as usize];
        let mut actual = file_handle.read(&mut data)?;
        while actual < data.len() && !file_handle.finished_reading() {
            actual += file_handle.read(&mut data[actual..])?;
        }
        data.truncate(actual);
        data.shrink_to_fit();
        Ok(Self {
            data,
            requested_size: buffer_size,
            // The range determines the last buffer, while a direct handle
            // observes EOF only on a subsequent zero-byte read.
            last_buffer: std::sync::atomic::AtomicBool::new(
                file_handle.finished_reading() || file_handle.known_remaining() == Some(0),
            ),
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

#[derive(Debug)]
struct ManagerState {
    file_handle: CsvFileHandle,
    cached_buffers: Vec<Option<Arc<CsvBuffer>>>,
    /// Whether the last cached buffer is the last of the file.
    last_buffer_is_last: bool,
    done: bool,
    bytes_read: u64,
    reset_when_possible: HashSet<u64>,
}

/// The buffers of one file (DuckDB's `CSVBufferManager`).
#[derive(Debug)]
pub struct CsvBufferManager {
    state: Mutex<ManagerState>,
    path: roastedduck_common::ByteString,
    options: CsvReaderOptions,
    buffer_size: u64,
    pub skip_rows: u64,
    pub sniffing: Mutex<bool>,
    /// The counter of the file handle, read without waiting for a buffer being read.
    stored_bytes: Arc<AtomicU64>,
}

impl CsvBufferManager {
    /// Opens `path` and reads its first buffer.
    pub fn new(options: &CsvReaderOptions, path: &[u8]) -> Result<Self> {
        let file_handle = CsvFileHandle::open(path, options)?;
        Self::with_handle(options, path, file_handle)
    }

    pub fn with_handle(options: &CsvReaderOptions, path: &[u8], file_handle: CsvFileHandle) -> Result<Self> {
        let manager = Self {
            stored_bytes: Arc::clone(&file_handle.stored_bytes),
            state: Mutex::new(ManagerState {
                file_handle,
                cached_buffers: Vec::new(),
                last_buffer_is_last: false,
                done: false,
                bytes_read: 0,
                reset_when_possible: HashSet::new(),
            }),
            path: path.into(),
            options: options.clone(),
            buffer_size: options.buffer_size_option.value(),
            skip_rows: options.dialect_options.skip_rows.value(),
            sniffing: Mutex::new(false),
        };
        {
            let mut state = manager.lock();
            manager.initialize(&mut state)?;
        }
        Ok(manager)
    }

    fn lock(&self) -> MutexGuard<'_, ManagerState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `Initialize`: reads the first buffer.
    fn initialize(&self, state: &mut ManagerState) -> Result<()> {
        if state.cached_buffers.is_empty() {
            let buffer = CsvBuffer::read(&mut state.file_handle, self.buffer_size, 0)?;
            state.last_buffer_is_last = buffer.is_last();
            state.cached_buffers.push(Some(Arc::new(buffer)));
        }
        Ok(())
    }

    /// `ReadNextAndCacheIt`.
    fn read_next_and_cache_it(&self, state: &mut ManagerState) -> Result<bool> {
        if state.last_buffer_is_last {
            return Ok(false);
        }
        let next_idx = state.cached_buffers.len() as u64;
        let buffer = CsvBuffer::read(&mut state.file_handle, self.buffer_size, next_idx)?;
        if buffer.data.is_empty() {
            state.last_buffer_is_last = true;
            // The previous buffer becomes the last one.
            if let Some(Some(previous)) = state.cached_buffers.last() {
                previous.last_buffer.store(true, Ordering::Release);
            }
            return Ok(false);
        }
        state.last_buffer_is_last = buffer.is_last();
        state.bytes_read += buffer.data.len() as u64;
        state.cached_buffers.push(Some(Arc::new(buffer)));
        Ok(true)
    }

    /// `GetBuffer`: the buffer at `pos`, reading buffers up to it; `None` past the end.
    pub fn get_buffer(&self, pos: u64) -> Result<Option<CsvBufferHandle>> {
        let mut state = self.lock();
        if pos == 0 && state.done && state.cached_buffers.is_empty() {
            state.done = false;
            state.file_handle.reset(&self.options)?;
            state.last_buffer_is_last = false;
            self.initialize(&mut state)?;
        }
        while pos as usize >= state.cached_buffers.len() {
            if state.done {
                return Ok(None);
            }
            if !self.read_next_and_cache_it(&mut state)? {
                state.done = true;
            }
        }
        match &state.cached_buffers[pos as usize] {
            Some(buffer) => Ok(Some(buffer.pin())),
            None => Err(Error::internal("CSV buffer was released before it was scanned")),
        }
    }

    /// `ResetBuffer`: releases a buffer once every scanner is past it.
    pub fn reset_buffer(&self, buffer_idx: u64) {
        let mut state = self.lock();
        let index = buffer_idx as usize;
        if index >= state.cached_buffers.len() {
            return;
        }
        if buffer_idx == 0 && state.cached_buffers.len() > 1 {
            state.cached_buffers[0] = None;
            let mut current = buffer_idx + 1;
            while state.reset_when_possible.remove(&current) {
                state.cached_buffers[current as usize] = None;
                current += 1;
            }
            return;
        }
        if buffer_idx > 0 && state.cached_buffers[index - 1].is_none() {
            if state.cached_buffers[index]
                .as_ref()
                .is_some_and(|buffer| buffer.is_last())
            {
                state.cached_buffers.clear();
                state.reset_when_possible.clear();
                return;
            }
            state.cached_buffers[index] = None;
            let mut current = buffer_idx + 1;
            while state.reset_when_possible.remove(&current) {
                if let Some(slot) = state.cached_buffers.get_mut(current as usize) {
                    *slot = None;
                }
                current += 1;
            }
        } else {
            state.reset_when_possible.insert(buffer_idx);
        }
    }

    pub fn buffer_size(&self) -> u64 {
        self.buffer_size
    }

    /// `BufferCount`.
    pub fn buffer_count(&self) -> u64 {
        self.lock().cached_buffers.len() as u64
    }

    /// `Done`: every buffer was read at least once.
    pub fn done(&self) -> bool {
        self.lock().done
    }

    /// `ResetBufferManager`: restarts reading the file (after sniffing).
    pub fn reset_buffer_manager(&self) -> Result<()> {
        let mut state = self.lock();
        state.cached_buffers.clear();
        state.reset_when_possible.clear();
        state.file_handle.reset(&self.options)?;
        state.last_buffer_is_last = false;
        state.done = false;
        self.initialize(&mut state)
    }

    pub fn file_path(&self) -> &[u8] {
        &self.path
    }

    /// The bytes read from the stored file since the last call (`TakeStoredBytesRead`);
    /// the first scan of the file also counts the buffers the sniffer read.
    pub fn take_stored_bytes(&self) -> u64 {
        self.stored_bytes.swap(0, Ordering::Relaxed)
    }

    pub fn bytes_read(&self) -> u64 {
        self.lock().bytes_read
    }

    pub fn file_size(&self) -> u64 {
        self.lock().file_handle.file_size()
    }

    /// A pipe has no reliable length. The file handle tracks uncompressed
    /// bytes including the initial sniff buffer, even across short reads.
    pub fn estimated_file_size(&self) -> u64 {
        let state = self.lock();
        let handle = &state.file_handle;
        if handle.is_pipe {
            handle.file_size.max(handle.read_position)
        } else {
            handle.file_size
        }
    }

    pub fn compression(&self) -> FileCompressionType {
        self.lock().file_handle.compression()
    }

    pub fn set_sniffing(&self, sniffing: bool) {
        *self.sniffing.lock().unwrap_or_else(PoisonError::into_inner) = sniffing;
    }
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
