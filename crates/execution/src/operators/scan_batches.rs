//! The batches in which threads scan materialised chunks.

use roastedduck_types::STANDARD_VECTOR_SIZE;

/// Where each batch of consecutive chunks starts, and the end of the last one, for a sink that
/// asks for batches of about `preferred` rows (DuckDB's `GetColumnDataScanBatchSize`). Every
/// thread gets a batch if there are enough chunks.
pub(super) fn batch_offsets(
    chunk_sizes: impl Iterator<Item = usize>,
    rows: usize,
    preferred: u64,
    threads: usize,
) -> Vec<usize> {
    let limit = rows.div_ceil(threads.max(1)).max(STANDARD_VECTOR_SIZE);
    let target = usize::try_from(preferred).unwrap_or(usize::MAX).min(limit);
    let mut offsets = vec![0];
    let (mut end, mut buffered) = (0, 0);
    for size in chunk_sizes {
        end += 1;
        buffered += size;
        if buffered >= target {
            offsets.push(end);
            buffered = 0;
        }
    }
    if buffered != 0 {
        offsets.push(end);
    }
    offsets
}

#[cfg(test)]
mod tests {
    use super::batch_offsets;

    #[test]
    fn every_thread_gets_a_batch() {
        let batches = |chunks: usize, preferred, threads| {
            batch_offsets(
                std::iter::repeat_n(2048, chunks),
                chunks * 2048,
                preferred,
                threads,
            )
        };
        assert_eq!(batches(0, 122_880, 4), [0]);
        assert_eq!(batches(3, 122_880, 4), [0, 1, 2, 3]);
        assert_eq!(batches(10, 122_880, 4), [0, 3, 6, 9, 10]);
        assert_eq!(batches(10, 4096, 2), [0, 2, 4, 6, 8, 10]);
    }
}
