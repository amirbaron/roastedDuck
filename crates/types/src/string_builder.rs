//! Building string vectors row by row in one buffer.

use crate::validity::NullRows;
use crate::{LogicalType, StringHeap, StringT, Vector};

/// The strings of a VARCHAR or BLOB vector under construction, all in one buffer.
#[derive(Debug, Default)]
pub struct StringVectorBuilder {
    bytes: Vec<u8>,
    /// Where each row ends in `bytes`.
    ends: Vec<usize>,
    nulls: NullRows,
}

impl StringVectorBuilder {
    /// A builder for about `rows` rows.
    pub fn with_capacity(rows: usize) -> Self {
        Self {
            ends: Vec::with_capacity(rows),
            ..Self::default()
        }
    }

    /// The number of finished rows.
    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    /// The buffer to append the string of the next row to, before [`Self::finish_row`].
    pub fn buffer(&mut self) -> &mut Vec<u8> {
        &mut self.bytes
    }

    /// Ends a row: its string is what was appended to the buffer since the row before it.
    pub fn finish_row(&mut self) {
        self.ends.push(self.bytes.len());
    }

    pub fn push(&mut self, string: &[u8]) {
        self.bytes.extend_from_slice(string);
        self.finish_row();
    }

    pub fn push_null(&mut self) {
        self.nulls.push(self.ends.len());
        self.finish_row();
    }

    /// The rows as a flat vector of type `ty`.
    pub fn finish(self, ty: LogicalType) -> Vector {
        if self.bytes.is_empty() {
            // Only NULLs and empty strings, which are all zeros.
            let mut vector = Vector::flat(ty, self.ends.len().max(1));
            vector.set_validity(self.nulls.finish());
            return vector;
        }
        let heap = StringHeap::from_bytes(self.bytes);
        let mut start = 0;
        let strings: Vec<StringT> = self
            .ends
            .iter()
            .map(|&end| {
                let string = if start == end {
                    StringT::default()
                } else {
                    heap.string_at(start, end - start)
                };
                start = end;
                string
            })
            .collect();
        let mut vector = Vector::flat_from_slice(ty, &strings);
        vector.add_heap(heap);
        vector.set_validity(self.nulls.finish());
        vector
    }
}
