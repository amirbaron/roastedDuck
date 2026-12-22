//! Read-ahead for handles that are read in small pieces.
use roastedduck_common::Result;

/// The bytes around the last read: reads smaller than the
/// buffer are served from one range request of its size, which doubles from
/// `INITIAL_READ_BUFFER_LEN` to `MAXIMUM_READ_BUFFER_LEN` while reads stay sequential.
pub(crate) struct ReadBuffer {
    /// The buffered bytes (`buffer_start..buffer_end`).
    data: Vec<u8>,
    start: u64,
    /// `read_buffer.GetSize()`.
    capacity: u64,
    /// The offset and length of the last range request (`range_request_statistics`).
    last_request: Option<(u64, u64)>,
}

impl ReadBuffer {
    const INITIAL_LEN: u64 = 1 << 20;
    const MAXIMUM_LEN: u64 = 32 << 20;

    /// `AdaptReadBufferSize`, before the buffer is refilled at `next_offset`.
    fn adapt(&mut self, next_offset: u64) {
        if self
            .last_request
            .is_some_and(|(offset, length)| offset + length == next_offset)
            && self.capacity < Self::MAXIMUM_LEN
        {
            self.capacity *= 2;
        }
    }

    /// The buffered part of `HTTPFileSystem::ReadInternal` for a file of `size` bytes:
    /// fills `out` from `offset`, which must lie inside the file. `fetch` is one range
    /// request (`TryRangeRequest`); when it returns `false` the read is abandoned.
    pub(crate) fn read(
        &mut self,
        size: u64,
        offset: u64,
        out: &mut [u8],
        mut fetch: impl FnMut(u64, &mut [u8]) -> Result<bool>,
    ) -> Result<bool> {
        let buffer_end = self.start + self.data.len() as u64;
        let (mut index, mut available) = if offset >= self.start && offset < buffer_end {
            ((offset - self.start) as usize, (buffer_end - offset) as usize)
        } else {
            (0, 0)
        };
        let mut done = 0;
        loop {
            let copied = available.min(out.len() - done);
            out[done..done + copied].copy_from_slice(&self.data[index..index + copied]);
            done += copied;
            if done == out.len() {
                return Ok(true);
            }
            let position = offset + done as u64;
            let remaining = (out.len() - done) as u64;
            if remaining > self.capacity.min(size - position) {
                // More than the buffer holds: read the rest directly.
                if !fetch(position, &mut out[done..])? {
                    return Ok(false);
                }
                self.last_request = Some((position, remaining));
                return Ok(true);
            }
            self.adapt(position);
            let length = self.capacity.min(size - position);
            self.data.clear();
            self.data.resize(length as usize, 0);
            self.start = position;
            let filled = fetch(position, &mut self.data);
            if !matches!(filled, Ok(true)) {
                // Nothing of a failed or abandoned request stays buffered.
                self.data.clear();
                return filled;
            }
            self.last_request = Some((position, length));
            index = 0;
            available = length as usize;
        }
    }
}

impl Default for ReadBuffer {
    fn default() -> Self {
        Self {
            data: Vec::new(),
            start: 0,
            capacity: Self::INITIAL_LEN,
            last_request: None,
        }
    }
}

impl std::fmt::Debug for ReadBuffer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReadBuffer")
            .field("start", &self.start)
            .field("len", &self.data.len())
            .field("capacity", &self.capacity)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::io_error;

    const MB: u64 = 1 << 20;

    /// Reads `length` bytes at `offset` of a `size`-byte file whose byte `i` is `i % 251`,
    /// checks them, and returns the ranges requested.
    fn read(buffer: &mut ReadBuffer, size: u64, offset: u64, length: usize) -> Vec<(u64, u64)> {
        let mut requests = Vec::new();
        let mut out = vec![0; length];
        let read = buffer.read(size, offset, &mut out, |position, bytes| {
            requests.push((position, bytes.len() as u64));
            for (index, byte) in bytes.iter_mut().enumerate() {
                *byte = ((position + index as u64) % 251) as u8;
            }
            Ok(true)
        });
        assert!(read.unwrap());
        assert!(
            out.iter()
                .enumerate()
                .all(|(index, byte)| *byte == ((offset + index as u64) % 251) as u8)
        );
        requests
    }

    #[test]
    fn sequential_reads_double_the_buffer() {
        let size = 80 * MB;
        let mut buffer = ReadBuffer::default();
        let mut requests = Vec::new();
        let mut offset = 0;
        while offset < size {
            requests.extend(read(&mut buffer, size, offset, 32 << 10));
            offset += 32 << 10;
        }
        assert_eq!(
            requests,
            [
                (0, MB),
                (MB, 2 * MB),
                (3 * MB, 4 * MB),
                (7 * MB, 8 * MB),
                (15 * MB, 16 * MB),
                (31 * MB, 32 * MB),
                (63 * MB, 17 * MB),
            ]
        );
    }

    #[test]
    fn a_rewind_keeps_the_grown_buffer() {
        let size = 10 * MB;
        let mut buffer = ReadBuffer::default();
        let mut offset = 0;
        while offset < size {
            read(&mut buffer, size, offset, 64 << 10);
            offset += 64 << 10;
        }
        // 1, 2, 4 MiB and the rest were read; the buffer is now 8 MiB.
        assert_eq!(read(&mut buffer, size, 0, 64 << 10), [(0, 8 * MB)]);
        assert_eq!(read(&mut buffer, size, 64 << 10, 64 << 10), []);
        assert_eq!(read(&mut buffer, size, 8 * MB, 10), [(8 * MB, 2 * MB)]);
    }

    #[test]
    fn large_reads_bypass_the_buffer() {
        let size = 10 * MB;
        let mut buffer = ReadBuffer::default();
        assert_eq!(read(&mut buffer, size, 0, 3 * MB as usize), [(0, 3 * MB)]);
        // The direct read counts as the last request: the next refill is sequential.
        assert_eq!(read(&mut buffer, size, 3 * MB, 10), [(3 * MB, 2 * MB)]);
        // A read that starts inside the buffer takes its tail before going direct.
        assert_eq!(
            read(&mut buffer, size, 4 * MB, 5 * MB as usize),
            [(5 * MB, 4 * MB)]
        );
        // The end of the file bounds the buffer.
        assert_eq!(read(&mut buffer, size, 9 * MB, MB as usize), [(9 * MB, MB)]);
    }

    #[test]
    fn a_failed_refill_leaves_nothing_buffered() {
        let mut buffer = ReadBuffer::default();
        let mut out = [0; 16];
        let failed = buffer.read(4 * MB, 0, &mut out, |_, _| Err(io_error("refused")));
        assert!(failed.is_err());
        let abandoned = buffer.read(4 * MB, 0, &mut out, |_, _| Ok(false));
        assert!(!abandoned.unwrap());
        assert_eq!(read(&mut buffer, 4 * MB, 0, 16), [(0, MB)]);
    }
}
