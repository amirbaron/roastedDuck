//! A run of values of one column stored in one block (DuckDB's `ColumnSegment`).
//!
//! # Memory safety of block access
//! Segment bytes live in buffer-managed blocks and are read through raw pointers of a
//! pin ([`SegmentBuffer`]). A segment is appended to by one writer at a time (the owner
//! of the column's append state); concurrent readers only access rows below the
//! published `count`, whose bytes the writer never touches again (DuckDB's append-only
//! invariant). Writers write rows at and above `count` and publish them with a release
//! store; readers load `count` with acquire. Vectors may read those rows in place for as
//! long as they share the pin. The only exceptions — reverting appends and
//! compacting a segment at checkpoint — happen while no reader can observe the affected
//! rows.

use std::any::Any;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use roastedduck_buffer::{
    BlockHandle, BlockId, BlockManager, BufferHandle, BufferManager, INVALID_BLOCK, MemoryTag,
};
use roastedduck_common::{Error, Result};
use roastedduck_types::{LogicalType, LogicalTypeId, PhysicalType, Vector};

use crate::compression::{self, CompressionType, SegmentScan, constant, uncompressed};
use crate::statistics::BaseStatistics;

/// Whether a segment is still appendable memory or written by a checkpoint (to the
/// database file, or to memory for an in-memory database).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentType {
    Transient,
    Persistent,
}

/// A block of the temporary block manager that the small transient segments of a row
/// group's columns (but each column's first, until a column made the block) share, so that
/// they can be offloaded together (DuckDB's `SuballocationBlock`, owned by the row group
/// and handed to the next one an append continues into).
#[derive(Debug, Default)]
pub struct SuballocationBlock {
    block: Option<Arc<BlockHandle>>,
    /// Bytes of `block` given to segments.
    allocated: usize,
}

/// A [`SuballocationBlock`] shared by the appends to the columns of a row group.
pub type SharedSuballocation = Arc<Mutex<SuballocationBlock>>;

impl SuballocationBlock {
    /// Whether segments are carved from a block already.
    pub(crate) fn has_block(&self) -> bool {
        self.block.is_some()
    }

    /// A transient segment of `segment_size` bytes from the block, or from a new one when
    /// it is full (`CreateTransientSegment`).
    pub(crate) fn create_transient_segment(
        &mut self,
        buffer_manager: &BufferManager,
        block_manager: &dyn BlockManager,
        ty: LogicalType,
        segment_size: usize,
    ) -> Result<ColumnSegment> {
        let block_size = block_manager.block_size();
        let block = match &self.block {
            Some(block) if self.allocated + segment_size <= block_size => Arc::clone(block),
            _ => {
                let pin = buffer_manager.allocate_for(MemoryTag::InMemoryTable, block_manager, false)?;
                let block = Arc::clone(pin.block());
                self.block = Some(Arc::clone(&block));
                self.allocated = 0;
                block
            }
        };
        let offset = self.allocated;
        self.allocated += segment_size;
        ColumnSegment::create_transient_in(buffer_manager, block_manager, ty, block, offset, segment_size)
    }
}

/// A pinned view of a segment's bytes. Cloning shares the pin, so vectors holding strings
/// that point into the block can keep it loaded.
#[derive(Clone, Debug)]
pub struct SegmentBuffer {
    handle: Arc<BufferHandle>,
    offset: usize,
}

impl SegmentBuffer {
    pub(crate) fn new(handle: BufferHandle, offset: usize) -> Self {
        Self {
            handle: Arc::new(handle),
            offset,
        }
    }

    /// Bytes available from the segment start to the end of the block.
    pub fn len(&self) -> usize {
        self.handle.len().saturating_sub(self.offset)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn check(&self, start: usize, len: usize) -> Result<()> {
        if start.checked_add(len).is_none_or(|end| end > self.len()) {
            return Err(Error::internal(format!(
                "segment access {start}+{len} out of bounds of a {} byte buffer",
                self.len()
            )));
        }
        Ok(())
    }

    /// Bytes `start..start + len` of the segment.
    ///
    /// # Safety
    /// No one may write these bytes while the returned slice lives (see the module
    /// documentation: only rows below a segment's published count may be read).
    pub(crate) unsafe fn bytes(&self, start: usize, len: usize) -> Result<&[u8]> {
        self.check(start, len)?;
        // SAFETY: in bounds of the pinned block (checked above); the pin keeps the memory
        // alive for the lifetime of `self`; absence of writers is the caller's contract.
        Ok(unsafe { std::slice::from_raw_parts(self.handle.as_ptr().add(self.offset + start), len) })
    }

    /// Copies `data` to `start..start + data.len()`.
    ///
    /// # Safety
    /// No one may read or write these bytes concurrently: they must lie at or after the
    /// published end of the segment, or the segment must not be shared yet.
    pub(crate) unsafe fn write(&self, start: usize, data: &[u8]) -> Result<()> {
        self.check(start, data.len())?;
        // SAFETY: in bounds (checked above); exclusivity is the caller's contract.
        unsafe {
            std::ptr::copy_nonoverlapping(
                data.as_ptr(),
                self.handle.as_ptr().add(self.offset + start),
                data.len(),
            );
        }
        Ok(())
    }

    /// Reads a little-endian `u32` at `start`.
    ///
    /// # Safety
    /// As for [`SegmentBuffer::bytes`].
    pub(crate) unsafe fn read_u32(&self, start: usize) -> Result<u32> {
        // SAFETY: forwarded contract.
        let bytes = unsafe { self.bytes(start, 4)? };
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    /// Keeps the pinned block alive in `vector` (for strings pointing into it).
    pub(crate) fn keep_alive_in(&self, vector: &mut Vector) {
        vector.add_keep_alive(self.pin());
    }

    /// The pin of the block, shared with what reads the block in place.
    pub(crate) fn pin(&self) -> Arc<dyn Any + Send + Sync> {
        self.handle.clone()
    }
}

/// A pin of a persistent segment's block, whose bytes never change once the segment is
/// loaded from (or written to) the database file. Compressed segments are only read
/// through this view.
#[derive(Clone, Debug)]
pub(crate) struct PersistentData {
    /// Keeps the block pinned.
    _pin: SegmentBuffer,
    /// The bytes from the start of the segment to the end of its block, located once: a
    /// pinned block stays where it is, and `bytes` lends them for no longer than `self`,
    /// which holds the pin. Scans read them per group of values.
    bytes: &'static [u8],
}

impl PersistentData {
    fn new(buffer: SegmentBuffer) -> Self {
        let len = buffer.len();
        // SAFETY: persistent blocks are immutable (only transient segments are appended
        // to), and the pin held by `buffer` keeps the memory in place while it lives.
        let bytes = unsafe { buffer.bytes(0, len) }.unwrap_or(&[]);
        // SAFETY: the slice is only handed out by `bytes(&self)`, bounded by `self`, which
        // owns `buffer` and so the pin keeping the memory alive.
        let bytes = unsafe { std::slice::from_raw_parts(bytes.as_ptr(), bytes.len()) };
        Self { _pin: buffer, bytes }
    }

    /// The bytes from the start of the segment to the end of its block.
    pub(crate) fn bytes(&self) -> &[u8] {
        self.bytes
    }
}

impl AsRef<[u8]> for PersistentData {
    fn as_ref(&self) -> &[u8] {
        self.bytes()
    }
}

/// An in-memory block holding uncompressed strings too large for the segment
/// (DuckDB's `StringBlock`).
#[derive(Debug)]
pub(crate) struct OverflowBlock {
    pub block: Arc<BlockHandle>,
    pub size: usize,
    pub used: usize,
}

/// Mutable state of a string segment: overflow storage for big strings.
#[derive(Debug, Default)]
pub(crate) struct StringSegmentState {
    /// In-memory overflow blocks, the one being filled last.
    pub memory_blocks: Vec<OverflowBlock>,
}

/// The per-scan state of a segment.
#[derive(Debug)]
pub enum SegmentScanState {
    /// A pin of the segment's block.
    Pinned(SegmentBuffer),
    /// The segment has no block (constant encodings).
    NoBlock,
    /// The scan state of a compressed segment.
    Compressed(Box<dyn SegmentScan>),
}

/// Append state of a transient segment: its block, pinned for the append.
#[derive(Debug)]
pub struct SegmentAppendState {
    pub(crate) buffer: SegmentBuffer,
}

/// How values of a type are laid out in uncompressed segments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    /// `width` bytes per row.
    Fixed(usize),
    /// One bit per row in 64-bit words (bit set = valid).
    Validity,
    /// A dictionary of string bytes with an offset per row.
    Strings,
}

impl Layout {
    pub(crate) fn of(ty: &LogicalType) -> Result<Self> {
        Ok(match ty.physical_type() {
            PhysicalType::Bit => Self::Validity,
            PhysicalType::Varchar => Self::Strings,
            // LIST columns store the cumulative end offset of each list as a u64.
            PhysicalType::List => Self::Fixed(8),
            PhysicalType::Struct | PhysicalType::Array | PhysicalType::Unknown | PhysicalType::Invalid => {
                return Err(Error::internal(format!("type {ty} has no segment layout")));
            }
            other => Self::Fixed(other.size()),
        })
    }
}

/// A segment of a column: a block (or nothing, for constant segments), the number of
/// rows it holds, and its statistics.
#[derive(Debug)]
pub struct ColumnSegment {
    ty: LogicalType,
    layout: Layout,
    compression: CompressionType,
    segment_type: SegmentType,
    /// Where the segment's bytes are. Only the segments an optimistic write placed in a
    /// block whose id is assigned later move (`PartialBlock::Flush`, which converts them to
    /// persistent, and `PartialBlockManager::Merge`).
    location: RwLock<SegmentLocation>,
    /// Usable size of a block of the segment's block manager.
    block_size: usize,
    /// Published row count; see the module documentation.
    count: AtomicU64,
    stats: Mutex<BaseStatistics>,
    string_state: Mutex<StringSegmentState>,
    buffer_manager: BufferManager,
    /// The overflow string blocks of a persistent string segment
    /// (`UncompressedStringSegmentState::on_disk_blocks`): on disk, or the in-memory
    /// blocks of the segment of an in-memory database.
    overflow_blocks: Vec<BlockId>,
    /// The registered blocks of `overflow_blocks` that are on disk. Like the segment's own
    /// block, they are not reused for other data while the segment exists, even if a
    /// checkpoint freed them (DuckDB registers a block when it is first read,
    /// `UncompressedStringSegmentState::GetHandle`).
    overflow_handles: Vec<Arc<BlockHandle>>,
    /// The size of the segment's data as last written (`data_size_in_bytes`, stored as the
    /// `byte_size` of its `DataPointer` since v2.0.0).
    byte_size: Option<u32>,
}

/// The block of a segment, its id (`INVALID_BLOCK` for transient segments), and the
/// segment's offset and size in it.
#[derive(Debug)]
struct SegmentLocation {
    block: Option<Arc<BlockHandle>>,
    block_id: BlockId,
    offset: usize,
    segment_size: usize,
}

impl SegmentLocation {
    fn new(
        block: Option<Arc<BlockHandle>>,
        block_id: BlockId,
        offset: usize,
        segment_size: usize,
    ) -> RwLock<Self> {
        RwLock::new(Self {
            block,
            block_id,
            offset,
            segment_size,
        })
    }
}

impl ColumnSegment {
    /// A segment stored in the database file (`ColumnSegment::CreatePersistentSegment`):
    /// uncompressed segments refer to their block, constant ones need none.
    #[allow(clippy::too_many_arguments)]
    pub fn create_persistent(
        buffer_manager: &BufferManager,
        block_manager: &Arc<dyn BlockManager>,
        block_id: BlockId,
        offset: usize,
        ty: LogicalType,
        count: u64,
        compression: CompressionType,
        stats: BaseStatistics,
        overflow_blocks: Vec<BlockId>,
    ) -> Result<Self> {
        match compression {
            CompressionType::Constant | CompressionType::Empty => {
                let mut segment = Self::create_constant(buffer_manager, ty, count, stats);
                segment.compression = compression;
                Ok(segment)
            }
            CompressionType::Auto | CompressionType::PforDelta => Err(Error::not_implemented(format!(
                "reading {compression} compressed segments"
            ))),
            // `CreatePersistentSegment`: only the constant and empty-validity functions
            // (`supports_null_block`) have no block.
            _ if block_id == INVALID_BLOCK => Err(Error::new(
                roastedduck_common::ErrorKind::DataCorruption,
                format!(
                    "Persistent {} segment is missing its data block",
                    compression.name()
                ),
            )),
            _ => {
                let layout = Layout::of(&ty)?;
                let block = buffer_manager.register_block(block_manager, block_id);
                block.release_on_unpin();
                let overflow_handles =
                    Self::register_overflow_blocks(buffer_manager, block_manager, &overflow_blocks);
                Ok(Self {
                    ty,
                    layout,
                    compression,
                    segment_type: SegmentType::Persistent,
                    location: SegmentLocation::new(
                        Some(block),
                        block_id,
                        offset,
                        block_manager.block_size().saturating_sub(offset),
                    ),
                    block_size: block_manager.block_size(),
                    count: AtomicU64::new(count),
                    stats: Mutex::new(stats),
                    string_state: Mutex::default(),
                    buffer_manager: buffer_manager.clone(),
                    overflow_blocks,
                    overflow_handles,
                    byte_size: None,
                })
            }
        }
    }

    /// A segment an optimistic write placed at `offset` of a block that is not written
    /// yet: it reads the block's transient buffer `block` until the block is written and
    /// the segment moved to it (DuckDB's segment keeps its transient block until
    /// `PartialBlock::Flush`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_pending(
        buffer_manager: &BufferManager,
        block_manager: &Arc<dyn BlockManager>,
        block: Arc<BlockHandle>,
        offset: usize,
        ty: LogicalType,
        count: u64,
        compression: CompressionType,
        stats: BaseStatistics,
        overflow_blocks: Vec<BlockId>,
    ) -> Result<Self> {
        let layout = Layout::of(&ty)?;
        let block_id = block.block_id();
        let overflow_handles =
            Self::register_overflow_blocks(buffer_manager, block_manager, &overflow_blocks);
        Ok(Self {
            ty,
            layout,
            compression,
            segment_type: SegmentType::Persistent,
            location: SegmentLocation::new(
                Some(block),
                block_id,
                offset,
                block_manager.block_size() - offset,
            ),
            block_size: block_manager.block_size(),
            count: AtomicU64::new(count),
            stats: Mutex::new(stats),
            string_state: Mutex::default(),
            buffer_manager: buffer_manager.clone(),
            overflow_blocks,
            overflow_handles,
            byte_size: None,
        })
    }

    /// A segment an in-memory checkpoint compressed into `block` at `offset`
    /// (`InMemoryPartialBlock::AddSegmentToTail`, which makes it persistent): it is never
    /// written again unless updated, and an uncompressed string segment keeps its big
    /// strings in `string_blocks`. Its block id is the temporary one of `block`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_in_memory(
        buffer_manager: &BufferManager,
        block: Arc<BlockHandle>,
        offset: usize,
        block_size: usize,
        ty: LogicalType,
        count: u64,
        compression: CompressionType,
        stats: BaseStatistics,
        string_blocks: Vec<Arc<BlockHandle>>,
    ) -> Result<Self> {
        let layout = Layout::of(&ty)?;
        let block_id = block.block_id();
        let overflow_blocks = string_blocks.iter().map(|block| block.block_id()).collect();
        let memory_blocks = string_blocks
            .into_iter()
            .map(|block| {
                let size = usize::try_from(block.memory_usage()).unwrap_or(usize::MAX);
                OverflowBlock {
                    block,
                    size,
                    used: size,
                }
            })
            .collect();
        Ok(Self {
            ty,
            layout,
            compression,
            segment_type: SegmentType::Persistent,
            location: SegmentLocation::new(Some(block), block_id, offset, block_size - offset),
            block_size,
            count: AtomicU64::new(count),
            stats: Mutex::new(stats),
            string_state: Mutex::new(StringSegmentState { memory_blocks }),
            buffer_manager: buffer_manager.clone(),
            overflow_blocks,
            overflow_handles: Vec::new(),
            byte_size: None,
        })
    }

    fn register_overflow_blocks(
        buffer_manager: &BufferManager,
        block_manager: &Arc<dyn BlockManager>,
        blocks: &[BlockId],
    ) -> Vec<Arc<BlockHandle>> {
        blocks
            .iter()
            .map(|&block_id| {
                let block = buffer_manager.register_block(block_manager, block_id);
                block.release_on_unpin();
                block
            })
            .collect()
    }

    /// The on-disk overflow block `block_id`, unless it is not one of the segment's.
    pub(crate) fn overflow_block(&self, block_id: BlockId) -> Option<&Arc<BlockHandle>> {
        self.overflow_handles
            .iter()
            .find(|block| block.block_id() == block_id)
    }

    /// The overflow string blocks of a persistent string segment.
    pub fn overflow_blocks(&self) -> &[BlockId] {
        &self.overflow_blocks
    }

    /// The size of the segment's data as last written (`GetByteSize`), if known.
    pub fn byte_size(&self) -> Option<u32> {
        self.byte_size
    }

    /// Records the size of the segment's data (the `byte_size` of the `DataPointer` it is
    /// read from; `CreatePersistentSegment`).
    #[must_use]
    pub fn with_byte_size(mut self, byte_size: Option<u32>) -> Self {
        self.byte_size = byte_size;
        self
    }
    /// An empty uncompressed segment of `segment_size` bytes at `offset` of `block`, a block
    /// shared with other small segments (`SuballocationBlock::CreateTransientSegment`).
    pub(crate) fn create_transient_in(
        buffer_manager: &BufferManager,
        block_manager: &dyn BlockManager,
        ty: LogicalType,
        block: Arc<BlockHandle>,
        offset: usize,
        segment_size: usize,
    ) -> Result<Self> {
        let layout = Layout::of(&ty)?;
        let stats = BaseStatistics::create_empty(ty.clone());
        let segment = Self {
            ty,
            layout,
            compression: CompressionType::Uncompressed,
            segment_type: SegmentType::Transient,
            location: SegmentLocation::new(Some(block), INVALID_BLOCK, offset, segment_size),
            block_size: block_manager.block_size(),
            count: AtomicU64::new(0),
            stats: Mutex::new(stats),
            string_state: Mutex::default(),
            buffer_manager: buffer_manager.clone(),
            overflow_blocks: Vec::new(),
            overflow_handles: Vec::new(),
            byte_size: None,
        };
        uncompressed::init_segment(&segment)?;
        Ok(segment)
    }

    /// An empty uncompressed segment of `segment_size` bytes in fresh memory
    /// (`ColumnSegment::CreateTransientSegment`).
    pub fn create_transient(
        buffer_manager: &BufferManager,
        block_manager: &dyn BlockManager,
        ty: LogicalType,
        segment_size: usize,
    ) -> Result<Self> {
        let layout = Layout::of(&ty)?;
        let block = if segment_size < block_manager.block_size() {
            buffer_manager.register_small_memory(MemoryTag::InMemoryTable, segment_size)?
        } else {
            let pin = buffer_manager.allocate_for(MemoryTag::InMemoryTable, block_manager, false)?;
            Arc::clone(pin.block())
        };
        let stats = BaseStatistics::create_empty(ty.clone());
        let segment = Self {
            ty,
            layout,
            compression: CompressionType::Uncompressed,
            segment_type: SegmentType::Transient,
            location: SegmentLocation::new(Some(block), INVALID_BLOCK, 0, segment_size),
            block_size: block_manager.block_size(),
            count: AtomicU64::new(0),
            stats: Mutex::new(stats),
            string_state: Mutex::default(),
            buffer_manager: buffer_manager.clone(),
            overflow_blocks: Vec::new(),
            overflow_handles: Vec::new(),
            byte_size: None,
        };
        uncompressed::init_segment(&segment)?;
        Ok(segment)
    }

    /// A segment of `count` rows whose values are all described by `stats`
    /// (`COMPRESSION_CONSTANT`): every value equals the minimum, or all are NULL.
    pub fn create_constant(
        buffer_manager: &BufferManager,
        ty: LogicalType,
        count: u64,
        stats: BaseStatistics,
    ) -> Self {
        let layout = Layout::of(&ty).unwrap_or(Layout::Fixed(0));
        let compression = if ty.id() == LogicalTypeId::Validity && !stats.can_have_null() {
            CompressionType::Empty
        } else {
            CompressionType::Constant
        };
        Self {
            ty,
            layout,
            compression,
            segment_type: SegmentType::Persistent,
            location: SegmentLocation::new(None, INVALID_BLOCK, 0, 0),
            block_size: 0,
            count: AtomicU64::new(count),
            stats: Mutex::new(stats),
            string_state: Mutex::default(),
            buffer_manager: buffer_manager.clone(),
            overflow_blocks: Vec::new(),
            overflow_handles: Vec::new(),
            byte_size: None,
        }
    }

    pub fn logical_type(&self) -> &LogicalType {
        &self.ty
    }

    pub(crate) fn layout(&self) -> Layout {
        self.layout
    }

    pub fn compression(&self) -> CompressionType {
        self.compression
    }

    pub fn segment_type(&self) -> SegmentType {
        self.segment_type
    }

    /// Published row count.
    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Acquire)
    }

    pub(crate) fn set_count(&self, count: u64) {
        self.count.store(count, Ordering::Release);
    }

    fn location(&self) -> std::sync::RwLockReadGuard<'_, SegmentLocation> {
        self.location.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn segment_size(&self) -> usize {
        self.location().segment_size
    }

    /// Usable size of a block of the segment's block manager.
    pub fn block_size(&self) -> usize {
        self.block_size
    }

    pub fn block_id(&self) -> BlockId {
        self.location().block_id
    }

    pub fn block_offset(&self) -> usize {
        self.location().offset
    }

    pub fn block(&self) -> Option<Arc<BlockHandle>> {
        self.location().block.clone()
    }

    /// Moves a persistent segment to `offset` of `block` (`block_id`): the block an
    /// optimistic write placed it in was merged into another or written to the file
    /// (`MarkAsPersistent`).
    pub(crate) fn set_location(&self, block: Arc<BlockHandle>, block_id: BlockId, offset: usize) {
        let mut location = self.location.write().unwrap_or_else(PoisonError::into_inner);
        location.block = Some(block);
        location.block_id = block_id;
        location.offset = offset;
        location.segment_size = self.block_size - offset;
    }

    pub(crate) fn buffer_manager(&self) -> &BufferManager {
        &self.buffer_manager
    }

    /// The segment's zone map.
    pub fn statistics(&self) -> MutexGuard<'_, BaseStatistics> {
        self.stats.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn string_state(&self) -> MutexGuard<'_, StringSegmentState> {
        self.string_state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Pins the block of a persistent segment for reading.
    pub(crate) fn pin_persistent(&self) -> Result<PersistentData> {
        if self.segment_type != SegmentType::Persistent {
            return Err(Error::internal("reading a compressed transient segment"));
        }
        Ok(PersistentData::new(self.pin()?))
    }

    /// Pins the segment's block.
    pub(crate) fn pin(&self) -> Result<SegmentBuffer> {
        let (block, offset) = {
            let location = self.location();
            let block = location
                .block
                .clone()
                .ok_or_else(|| Error::internal("attempting to pin a segment without a block"))?;
            (block, location.offset)
        };
        Ok(SegmentBuffer::new(self.buffer_manager.pin(&block)?, offset))
    }

    /// Prepares a scan of this segment (`InitializeScan`).
    pub fn init_scan(&self) -> Result<SegmentScanState> {
        match self.compression {
            CompressionType::Constant | CompressionType::Empty => Ok(SegmentScanState::NoBlock),
            CompressionType::Uncompressed => Ok(SegmentScanState::Pinned(self.pin()?)),
            _ => Ok(SegmentScanState::Compressed(compression::init_scan(self)?)),
        }
    }

    /// Scans rows `start..start + count` of the segment into `result` (flat) starting at
    /// row `result_offset` (`ScanPartial`).
    pub fn scan(
        &self,
        state: &mut SegmentScanState,
        start: u64,
        count: usize,
        result: &mut Vector,
        result_offset: usize,
    ) -> Result<()> {
        match (self.compression, state) {
            (CompressionType::Constant | CompressionType::Empty, _) => {
                constant::scan(self, count, result, result_offset)
            }
            (CompressionType::Uncompressed, SegmentScanState::Pinned(buffer)) => {
                uncompressed::scan(self, buffer, start as usize, count, result, result_offset)
            }
            (_, SegmentScanState::Compressed(state)) => {
                state.scan(self, start as usize, count, result, result_offset)
            }
            (other, _) => Err(Error::internal(format!(
                "scan state does not match the {other} segment"
            ))),
        }
    }

    /// Rows fetched by id (late materialisation, index lookups) are read a few at a time and
    /// again by later queries: their blocks stay cached like DuckDB's.
    pub(super) fn keep_cached(&self) {
        if let Some(block) = &self.location().block {
            block.keep_cached();
        }
    }

    /// Reads row `row` of the segment into `result[result_index]` (`FetchRow`).
    pub fn fetch_row(&self, row: u64, result: &mut Vector, result_index: usize) -> Result<()> {
        self.fetch_rows(0, &[row], result, result_index)
    }

    /// Reads the rows `rows` of the segment, which begins at row `row_start`, into
    /// `result[result_index..]`. The segment stays pinned for all of them, as it does in
    /// DuckDB's `ColumnFetchState`.
    pub(super) fn fetch_rows(
        &self,
        row_start: u64,
        rows: &[u64],
        result: &mut Vector,
        result_index: usize,
    ) -> Result<()> {
        if rows
            .iter()
            .any(|&row| row < row_start || row - row_start >= self.count())
        {
            return Err(Error::internal(
                "ColumnSegment::FetchRow - row_id out of range for segment",
            ));
        }
        self.keep_cached();
        let mut rows = rows
            .iter()
            .map(|&row| (row - row_start) as usize)
            .zip(result_index..);
        match self.compression {
            CompressionType::Constant | CompressionType::Empty => {
                rows.try_for_each(|(_, index)| constant::scan(self, 1, result, index))
            }
            CompressionType::Uncompressed => {
                let buffer = self.pin()?;
                rows.try_for_each(|(row, index)| uncompressed::fetch_row(self, &buffer, row, result, index))
            }
            _ => {
                let mut state = compression::RowFetch::new(self)?;
                rows.try_for_each(|(row, index)| state.fetch_row(self, row, result, index))
            }
        }
    }

    /// Pins the segment for appending (`InitializeAppend`).
    pub fn init_append(&self) -> Result<SegmentAppendState> {
        if self.segment_type != SegmentType::Transient || self.compression != CompressionType::Uncompressed {
            return Err(Error::internal(
                "Attempting to init append to a segment without init_append method",
            ));
        }
        Ok(SegmentAppendState { buffer: self.pin()? })
    }

    /// Appends rows `offset..offset + count` of `vector`; returns how many fit
    /// (`Append`). The segment statistics are updated.
    /// Appends up to `count` rows of `vector` from `offset` (`ColumnSegment::Append`); the
    /// statistics of the rows appended go to `append_stats` (`ColumnAppendState::append_stats`)
    /// and to the segment's own.
    pub fn append(
        &self,
        state: &mut SegmentAppendState,
        vector: &Vector,
        offset: usize,
        count: usize,
        append_stats: &mut BaseStatistics,
    ) -> Result<usize> {
        let copied = uncompressed::append(self, &state.buffer, append_stats, vector, offset, count)?;
        self.statistics().merge(append_stats);
        Ok(copied)
    }

    /// Truncates the segment to `new_count` rows (`RevertAppend`).
    pub fn revert_append(&self, new_count: u64) -> Result<()> {
        if self.segment_type != SegmentType::Transient {
            return Err(Error::internal("reverting an append to a persistent segment"));
        }
        uncompressed::revert_append(self, new_count)?;
        self.set_count(new_count);
        Ok(())
    }
}
