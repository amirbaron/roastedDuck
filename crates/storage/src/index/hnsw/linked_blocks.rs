//! A stream of bytes in a chain of allocator segments (the extension's `LinkedBlock`).
//!
//! A segment starts with the pointer to the next one and fills a block. When the last segment
//! is exactly full, an empty one follows it.

use std::sync::Arc;

use roastedduck_common::{Error, Result};

use crate::index::art::ArtStorageInfo;
use crate::index::secondary::IndexBlocks;
use crate::index::{BufferLoader, FixedSizeAllocator, IndexBufferWriter, IndexPointer};

/// `Storage::DEFAULT_BLOCK_SIZE` less the allocator's bitmask.
const SEGMENT_SIZE: usize = 262_144 - 8 - 8;
/// The pointer to the next segment.
const LINK_SIZE: usize = 8;

/// The stored form of an index.
#[derive(Debug)]
pub(super) struct LinkedBlocks {
    allocator: FixedSizeAllocator,
    root: IndexPointer,
}

impl LinkedBlocks {
    pub fn new(blocks: &IndexBlocks) -> Result<Self> {
        Ok(Self {
            allocator: FixedSizeAllocator::new(
                SEGMENT_SIZE,
                blocks.block_size,
                blocks.buffer_manager.clone(),
            )?,
            root: IndexPointer::default(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.allocator.is_empty()
    }

    /// Frees the stream. Its blocks in the file are free after the next checkpoint.
    pub fn clear(&mut self) {
        self.allocator.reset();
        self.root.clear();
    }

    /// Registers a stored stream, which is read by [`Self::reader`].
    pub fn load(&mut self, info: &ArtStorageInfo, loader: Arc<dyn BufferLoader>) -> Result<()> {
        let [allocator] = info.allocator_infos.as_slice() else {
            return Err(Error::serialization(
                "invalid allocator count in index storage information",
            ));
        };
        if allocator.segment_size != SEGMENT_SIZE as u64 {
            return Err(Error::serialization(
                "invalid segment size in index storage information",
            ));
        }
        self.clear();
        self.allocator.set_loader(loader);
        self.allocator.init(allocator)?;
        self.root = IndexPointer::from_raw(info.root);
        Ok(())
    }

    pub fn reader(&self) -> Reader<'_> {
        Reader {
            allocator: &self.allocator,
            segment: self.root,
            position: LINK_SIZE,
            following: self.allocator.segment_count(),
        }
    }

    /// Replaces the stream with an empty one.
    pub fn writer(&mut self) -> Result<Writer<'_>> {
        self.clear();
        self.root = self.allocator.new_segment()?;
        Ok(Writer {
            segment: self.root,
            allocator: &mut self.allocator,
            position: LINK_SIZE,
        })
    }

    /// Writes the changed buffers (`HNSWIndex::SerializeToDisk`).
    pub fn serialize_to_disk(
        &mut self,
        writer: &mut dyn IndexBufferWriter,
        keep: &mut dyn FnMut(roastedduck_buffer::BlockId),
    ) -> Result<ArtStorageInfo> {
        self.allocator
            .serialize_buffers(&mut |data: &[u8]| writer.write(data), keep)?;
        writer.flush()?;
        Ok(self.info())
    }

    /// The description of the stream and the bytes of its buffers (`HNSWIndex::SerializeToWAL`).
    pub fn serialize_to_wal(&mut self) -> Result<(ArtStorageInfo, Vec<Vec<Vec<u8>>>)> {
        let buffers = vec![self.allocator.wal_buffers()?];
        Ok((self.info(), buffers))
    }

    fn info(&self) -> ArtStorageInfo {
        ArtStorageInfo {
            root: self.root.raw(),
            allocator_infos: vec![self.allocator.info()],
            ..ArtStorageInfo::default()
        }
    }
}

#[derive(Debug)]
pub(super) struct Reader<'a> {
    allocator: &'a FixedSizeAllocator,
    segment: IndexPointer,
    position: usize,
    /// How many links can be followed. The links of a damaged file may form a circle.
    following: usize,
}

impl Reader<'_> {
    pub fn read(&mut self, mut output: &mut [u8]) -> Result<()> {
        while !output.is_empty() {
            let segment = self.allocator.segment(self.segment)?;
            let (part, rest) = output.split_at_mut(output.len().min(SEGMENT_SIZE - self.position));
            part.copy_from_slice(&segment[self.position..][..part.len()]);
            self.position += part.len();
            output = rest;
            if self.position == SEGMENT_SIZE {
                self.following = self
                    .following
                    .checked_sub(1)
                    .ok_or_else(|| Error::serialization("the blocks of an index form a circle"))?;
                let link = segment.first_chunk().map_or(0, |link| u64::from_le_bytes(*link));
                self.segment = IndexPointer::from_raw(link);
                self.position = LINK_SIZE;
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(super) struct Writer<'a> {
    allocator: &'a mut FixedSizeAllocator,
    segment: IndexPointer,
    position: usize,
}

impl Writer<'_> {
    pub fn write(&mut self, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            let (part, rest) = data.split_at(data.len().min(SEGMENT_SIZE - self.position));
            self.allocator.segment_mut(self.segment)?[self.position..][..part.len()].copy_from_slice(part);
            self.position += part.len();
            data = rest;
            if self.position == SEGMENT_SIZE {
                let next = self.allocator.new_segment()?;
                self.allocator.segment_mut(self.segment)?[..LINK_SIZE]
                    .copy_from_slice(&next.raw().to_le_bytes());
                self.segment = next;
                self.position = LINK_SIZE;
            }
        }
        Ok(())
    }
}
