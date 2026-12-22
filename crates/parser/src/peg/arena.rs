//! Values that live as long as the parse tree they belong to (DuckDB's `ArenaAllocator` in
//! `src/parser/peg/`). The matchers make many results that no tree keeps, so freeing each of them
//! would take longer than matching.

use std::cell::RefCell;

const FIRST_CHUNK: usize = 64;
const LARGEST_CHUNK: usize = 4096;

#[derive(Debug)]
pub struct Arena<T> {
    /// No chunk grows beyond its first capacity, so values never move.
    chunks: RefCell<Vec<Vec<T>>>,
}

impl<T> Default for Arena<T> {
    fn default() -> Self {
        Self {
            chunks: RefCell::default(),
        }
    }
}

impl<T> Arena<T> {
    pub fn alloc(&self, value: T) -> &T {
        &self.alloc_all(std::iter::once(value))[0]
    }

    pub fn alloc_all(&self, values: impl ExactSizeIterator<Item = T>) -> &[T] {
        let count = values.len();
        let mut chunks = self.chunks.borrow_mut();
        let last = chunks.last().map_or(0, Vec::capacity);
        if chunks
            .last()
            .is_none_or(|chunk| chunk.capacity() - chunk.len() < count)
        {
            let capacity = (last * 2).clamp(FIRST_CHUNK, LARGEST_CHUNK).max(count);
            chunks.push(Vec::with_capacity(capacity));
        }
        let Some(chunk) = chunks.last_mut() else {
            return &[];
        };
        let start = chunk.len();
        chunk.extend(values.take(count));
        let added = &chunk[start..];
        // SAFETY: the values are initialized, and stay where they are until the arena is dropped:
        // the chunk has room for them, so it did not move, and nothing changes or removes them.
        unsafe { std::slice::from_raw_parts(added.as_ptr(), added.len()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_keep_their_place() {
        let arena = Arena::default();
        let texts: Vec<&String> = (0..10_000).map(|i| arena.alloc(i.to_string())).collect();
        let lists: Vec<&[String]> = (0..200)
            .map(|count| arena.alloc_all((0..count * 50).map(|i| i.to_string())))
            .collect();
        for (i, text) in texts.into_iter().enumerate() {
            assert_eq!(*text, i.to_string());
        }
        for (count, list) in lists.into_iter().enumerate() {
            assert_eq!(list.len(), count * 50);
            assert!(list.iter().enumerate().all(|(i, text)| *text == i.to_string()));
        }
    }
}
