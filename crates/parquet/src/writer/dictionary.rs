//! The dictionary of a row group's column (DuckDB's `PrimitiveDictionary`): a hash table with
//! linear probing over the distinct values, whose plain encodings make up the dictionary page.

use roastedduck_common::{Error, Result};
use roastedduck_types::StringT;

use super::types::WriteType;

/// The multiplier of the hashes (the golden ratio's bits).
const MULTIPLIER: u64 = 0x9e37_79b9_7f4a_7c15;

/// A value a dictionary keeps as it is.
pub trait DictionaryValue: Copy + PartialEq + Default + Send {
    fn dictionary_hash(self) -> u64;
}

/// Fibonacci hashing: the upper bits of consecutive numbers, or of multiples of a number, are
/// evenly spread, so that these rarely collide.
#[inline]
fn hash_word(word: u64) -> u64 {
    word.wrapping_mul(MULTIPLIER)
}

/// The product of two words, both halves of it.
#[inline]
fn hash_pair(first: u64, second: u64) -> u64 {
    let product = u128::from(first ^ MULTIPLIER) * u128::from(second ^ MULTIPLIER.rotate_left(32));
    product as u64 ^ (product >> 64) as u64
}

macro_rules! dictionary_value {
    ($($ty:ty),*) => {$(
        impl DictionaryValue for $ty {
            #[inline]
            fn dictionary_hash(self) -> u64 {
                hash_word(self as u64)
            }
        }
    )*};
}
dictionary_value!(i8, i16, i32, i64, u8, u16, u32, u64);

macro_rules! wide_dictionary_value {
    ($($ty:ty),*) => {$(
        impl DictionaryValue for $ty {
            #[inline]
            fn dictionary_hash(self) -> u64 {
                hash_pair(self as u64, (self >> 64) as u64)
            }
        }
    )*};
}
wide_dictionary_value!(i128, u128);

impl DictionaryValue for super::types::IntervalParts {
    #[inline]
    fn dictionary_hash(self) -> u64 {
        let (months, days, micros) = self;
        hash_pair(
            (u64::from(months as u32) << 32) | u64::from(days as u32),
            micros as u64,
        )
    }
}

/// The dictionary key methods of a [`WriteType`] whose key is the value itself.
macro_rules! value_key {
    () => {
        type Probe<'a> = Self::Src<'a>;
        #[inline]
        fn probe(batch: Self::Batch<'_>, row: usize) -> Self::Probe<'_> {
            Self::get(batch, row)
        }
        #[inline]
        fn dictionary_hash(src: Self::Src<'_>) -> u64 {
            src.dictionary_hash()
        }
        #[inline]
        fn key(src: Self::Src<'_>, _: u64, _: usize) -> Self::Key {
            src
        }
        #[inline]
        fn key_hash(key: &Self::Key) -> u64 {
            key.dictionary_hash()
        }
        #[inline]
        fn matches(key: &Self::Key, src: Self::Src<'_>, _: u64, _: &[u8]) -> bool {
            *key == src
        }
        #[inline]
        fn value<'a>(key: &Self::Key, _: &'a [u8]) -> Self::Src<'a> {
            *key
        }
    };
}
pub(super) use value_key;

/// A string to look for.
#[derive(Clone, Copy, Debug)]
pub struct StringProbe<'a> {
    value: &'a StringT,
    bytes: &'a [u8],
}

impl<'a> StringProbe<'a> {
    #[inline]
    pub fn new(value: &'a StringT, bytes: &'a [u8]) -> Self {
        Self { value, bytes }
    }
    #[inline]
    pub fn hash(self) -> u64 {
        if self.value.is_inlined() {
            let (first, last) = inlined_words(self.value);
            hash_pair(first, u64::from(last) | (self.value.len() as u64) << 32)
        } else {
            hash_long_string(self.bytes)
        }
    }
}

/// The bytes of an inlined string, zeros after its end.
#[inline]
fn inlined_words(string: &StringT) -> (u64, u32) {
    let bits = string.inlined_bits();
    (bits as u64, (bits >> 64) as u32)
}

/// Where a string is in the dictionary page (whose size is below 1 GB), and what tells it from
/// most others: its length with all bytes of a string that a [`StringT`] inlines, and with the
/// upper half of the hash of a longer one.
#[derive(Clone, Copy, Debug, Default)]
pub struct StringKey {
    first: u64,
    last: u32,
    length: u32,
    hash: u32,
    offset: u32,
}

impl StringKey {
    /// The key of a string whose plain encoding, its length and its bytes, starts at `offset`.
    pub fn new(string: &[u8], hash: u64, offset: usize) -> Self {
        let (first, last) = if string.len() <= StringT::INLINE_LENGTH {
            inlined_words(&StringT::inline(string))
        } else {
            (0, 0)
        };
        Self {
            first,
            last,
            length: string.len() as u32,
            hash: (hash >> 32) as u32,
            offset: (offset + size_of::<u32>()) as u32,
        }
    }
    #[inline]
    pub fn hash(self) -> u64 {
        u64::from(self.hash) << 32
    }
    #[inline(always)]
    pub fn matches(self, probe: StringProbe<'_>, hash: u64, target: &[u8]) -> bool {
        if self.length as usize != probe.value.len() {
            return false;
        }
        if probe.value.is_inlined() {
            (self.first, self.last) == inlined_words(probe.value)
        } else {
            self.hash == (hash >> 32) as u32 && self.bytes(target) == probe.bytes
        }
    }
    #[inline]
    pub fn bytes(self, target: &[u8]) -> &[u8] {
        &target[self.offset as usize..][..self.length as usize]
    }
}

/// The dictionary key methods of a [`WriteType`] of strings.
macro_rules! string_key {
    () => {
        type Probe<'a> = StringProbe<'a>;
        #[inline]
        fn probe(batch: Self::Batch<'_>, row: usize) -> Self::Probe<'_> {
            batch.probe(row)
        }
        #[inline]
        fn dictionary_hash(probe: StringProbe<'_>) -> u64 {
            probe.hash()
        }
        #[inline]
        fn key(src: &[u8], hash: u64, offset: usize) -> StringKey {
            StringKey::new(src, hash, offset)
        }
        #[inline]
        fn key_hash(key: &StringKey) -> u64 {
            key.hash()
        }
        #[inline]
        fn matches(key: &StringKey, probe: StringProbe<'_>, hash: u64, target: &[u8]) -> bool {
            key.matches(probe, hash, target)
        }
        #[inline]
        fn value<'a>(key: &StringKey, target: &'a [u8]) -> &'a [u8] {
            key.bytes(target)
        }
    };
}
pub(super) use string_key;

/// The hash of a string of more than 12 bytes.
#[inline]
fn hash_long_string(string: &[u8]) -> u64 {
    let word = |bytes: &[u8; 8]| u64::from_le_bytes(*bytes);
    let mut hash = hash_word(string.len() as u64);
    let (chunks, _) = string.as_chunks::<8>();
    let (pairs, _) = chunks.as_chunks::<2>();
    for [first, second] in pairs {
        hash = hash_pair(word(first) ^ hash, word(second));
    }
    // The rest, with bytes before it or, of less than 16 bytes, with the first ones.
    let rest = string.len().saturating_sub(16);
    let first = string[rest..].first_chunk().map_or(0, word);
    let last = string.last_chunk().map_or(0, word);
    hash_pair(first ^ hash, last)
}

/// `primitive_dictionary_entry_t`.
#[derive(Clone, Copy, Debug)]
struct Entry<K> {
    key: K,
    index: u32,
}

/// `INVALID_INDEX`: the index of an empty entry.
const EMPTY: u32 = u32::MAX;

/// Finds values in a [`Dictionary`].
#[derive(Clone, Copy, Debug)]
pub struct Lookup<'a, T: WriteType> {
    entries: &'a [Entry<T::Key>],
    shift: u32,
    target: &'a [u8],
}

impl<T: WriteType> Lookup<'_, T> {
    /// `GetIndex`: the index of a value.
    #[inline(always)]
    pub fn index(&self, probe: T::Probe<'_>) -> Option<u32> {
        let hash = T::dictionary_hash(probe);
        let mask = self.entries.len().wrapping_sub(1);
        let mut position = hash.unbounded_shr(self.shift) as usize & mask;
        // There are no entries before the first value.
        while let Some(entry) = self.entries.get(position) {
            if entry.index == EMPTY {
                return None;
            }
            if T::matches(&entry.key, probe, hash, self.target) {
                return Some(entry.index);
            }
            position = (position + 1) & mask;
        }
        None
    }

    /// The indexes of the values of `rows`, some at a time.
    #[inline]
    pub fn visit_indexes(
        &self,
        batch: T::Batch<'_>,
        rows: impl Iterator<Item = usize>,
        mut visit: impl FnMut(&[u32]),
    ) -> Result<()> {
        let mut indexes = [0; 256];
        let mut count = 0;
        for row in rows {
            let Some(index) = self.index(T::probe(batch, row)) else {
                return Err(Error::internal("value missing from the Parquet dictionary"));
            };
            indexes[count] = index;
            count += 1;
            if count == indexes.len() {
                visit(&indexes);
                count = 0;
            }
        }
        visit(&indexes[..count]);
        Ok(())
    }
}

/// The distinct values of a row group in first-seen order, until there are too many.
#[derive(Debug)]
pub struct Dictionary<T: WriteType> {
    /// A power of two of entries, at least twice the maximum size in the end as in DuckDB, which
    /// allocates them all at once: most columns need few.
    entries: Vec<Entry<T::Key>>,
    /// How many values the entries are for.
    capacity: usize,
    /// The upper bits of a hash that say where to look first.
    shift: u32,
    len: usize,
    /// The plain-encoded values in index order (`target_stream`).
    target: Vec<u8>,
    maximum_size: usize,
    /// The largest `target` allowed for string values.
    maximum_target_size: usize,
    full: bool,
}

impl<T: WriteType> Dictionary<T> {
    const INITIAL_ENTRIES: usize = 512;
    /// How many entries there are for a value while there are less than for the maximum size:
    /// with that many, nearly every value is found at the first entry looked at.
    const ENTRIES_PER_VALUE: usize = 8;

    pub fn new(maximum_size: usize, maximum_target_size: usize) -> Self {
        Self {
            entries: Vec::new(),
            capacity: 0,
            shift: 0,
            len: 0,
            target: Vec::new(),
            maximum_size: maximum_size.min(EMPTY as usize - 1),
            maximum_target_size,
            full: false,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether a value did not fit: the column is not dictionary encoded.
    pub fn is_full(&self) -> bool {
        self.full
    }

    /// Releases the values.
    pub fn reset(&mut self) {
        *self = Self::new(0, 0);
    }

    /// What finds the values that are in the dictionary now.
    #[inline]
    pub fn lookup(&self) -> Lookup<'_, T> {
        Lookup {
            entries: &self.entries,
            shift: self.shift,
            target: &self.target,
        }
    }

    /// `Insert` for the values of `rows`: adds the ones that are not there, unless the
    /// dictionary is full.
    pub fn insert_rows(&mut self, batch: T::Batch<'_>, rows: impl Iterator<Item = usize>) -> Result<()> {
        let mut rows = rows;
        while !self.full {
            let lookup = self.lookup();
            let Some(row) = rows.find(|&row| lookup.index(T::probe(batch, row)).is_none()) else {
                break;
            };
            self.add(T::get(batch, row), T::dictionary_hash(T::probe(batch, row)))?;
        }
        Ok(())
    }

    /// Adds a value that is not in the dictionary.
    #[cold]
    #[inline(never)]
    fn add(&mut self, src: T::Src<'_>, hash: u64) -> Result<()> {
        if self.len >= self.maximum_size {
            self.full = true;
            return Ok(());
        }
        let offset = self.target.len();
        T::write_plain(src, &mut self.target)?;
        if T::string_bytes(src).is_some() && self.target.len() > self.maximum_target_size {
            self.target.truncate(offset);
            self.full = true;
            return Ok(());
        }
        if self.len >= self.capacity {
            self.grow();
        }
        let entry = Entry {
            key: T::key(src, hash, offset),
            index: self.len as u32,
        };
        self.place(entry, hash);
        self.len += 1;
        Ok(())
    }

    fn grow(&mut self) {
        let maximum = (self.maximum_size * 2).next_power_of_two();
        let size = (self.entries.len() * 4).max(Self::INITIAL_ENTRIES).min(maximum);
        self.capacity = if size == maximum {
            self.maximum_size
        } else {
            size / Self::ENTRIES_PER_VALUE
        };
        let empty = Entry {
            key: T::Key::default(),
            index: EMPTY,
        };
        let entries = std::mem::replace(&mut self.entries, vec![empty; size]);
        self.shift = u64::BITS - size.trailing_zeros();
        for entry in entries.into_iter().filter(|entry| entry.index != EMPTY) {
            self.place(entry, T::key_hash(&entry.key));
        }
    }

    /// Puts an entry at the first empty position for its hash.
    fn place(&mut self, entry: Entry<T::Key>, hash: u64) {
        let mask = self.entries.len() - 1;
        let mut position = (hash >> self.shift) as usize;
        while self.entries[position].index != EMPTY {
            position = (position + 1) & mask;
        }
        self.entries[position] = entry;
    }

    /// `IterateValues`, in index order.
    pub fn for_each(&self, mut visit: impl FnMut(T::Src<'_>) -> Result<()>) -> Result<()> {
        let mut keys = vec![T::Key::default(); self.len];
        for entry in self.entries.iter().filter(|entry| entry.index != EMPTY) {
            keys[entry.index as usize] = entry.key;
        }
        keys.iter().try_for_each(|key| visit(T::value(key, &self.target)))
    }

    /// `TakeTargetData`.
    pub fn take_target(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.target)
    }
}

#[cfg(test)]
mod tests {
    use roastedduck_types::{LogicalType, Vector};

    use super::super::types::{Bytes, Integer, Numeric};
    use super::*;

    fn string_vector(strings: &[Vec<u8>]) -> Vector {
        let mut vector = Vector::flat(LogicalType::BLOB, strings.len());
        for (row, string) in strings.iter().enumerate() {
            let value = vector.add_string(string);
            vector.values_mut::<StringT>()[row] = value;
        }
        vector
    }

    type Strings = Bytes<true>;

    #[test]
    fn strings_keep_their_index() {
        let mut dictionary = Dictionary::<Strings>::new(5_000, 1 << 20);
        let strings: Vec<Vec<u8>> = (0..5_000usize)
            .map(|i| i.to_string().into_bytes().repeat(i % 7))
            .collect();
        let vector = string_vector(&strings);
        let batch = Strings::batch(&vector);
        dictionary.insert_rows(batch, 0..5_000).unwrap();
        dictionary.insert_rows(batch, (0..5_000).rev()).unwrap();
        let mut distinct: Vec<&Vec<u8>> = Vec::new();
        for string in &strings {
            if !distinct.contains(&string) {
                distinct.push(string);
            }
        }
        assert!(!dictionary.is_full());
        assert_eq!(dictionary.len(), distinct.len());
        let mut row = 0;
        dictionary
            .lookup()
            .visit_indexes(batch, 0..5_000, |indexes| {
                for &index in indexes {
                    assert_eq!(distinct[index as usize], &strings[row]);
                    row += 1;
                }
            })
            .unwrap();
        assert_eq!(row, 5_000);
        let mut visited = Vec::new();
        dictionary
            .for_each(|string| {
                visited.push(string.to_vec());
                Ok(())
            })
            .unwrap();
        assert!(visited.iter().eq(distinct.iter().copied()));
        let missing = string_vector(&[b"missing".to_vec(), b"a string that is missing".to_vec()]);
        for row in 0..2 {
            let probe = Strings::probe(Strings::batch(&missing), row);
            assert_eq!(dictionary.lookup().index(probe), None);
        }
    }

    #[test]
    fn a_dictionary_fills_up() {
        type Integers = Numeric<Integer>;
        let mut dictionary = Dictionary::<Integers>::new(1_000, 0);
        let mut insert = |values: &[i32]| {
            dictionary.insert_rows(values, 0..values.len()).unwrap();
            (dictionary.len(), dictionary.is_full())
        };
        let values: Vec<i32> = (0..1_000).map(|value| value * 65_536).collect();
        assert_eq!(insert(&values), (1_000, false));
        assert_eq!(insert(&[65_536]), (1_000, false));
        assert_eq!(insert(&[65_536, 1, 2]), (1_000, true));
        // The page of a dictionary of strings is limited as well.
        let vector = string_vector(&[b"abc".to_vec(), b"".to_vec()]);
        let batch = Strings::batch(&vector);
        let mut dictionary = Dictionary::<Strings>::new(1_000, 10);
        dictionary.insert_rows(batch, 0..1).unwrap();
        assert!(!dictionary.is_full());
        dictionary.insert_rows(batch, 0..2).unwrap();
        assert!(dictionary.is_full());
    }

    #[test]
    fn similar_strings_are_told_apart() {
        let mut strings = vec![Vec::new()];
        for length in [1, 2, 7, 8, 9, 12, 13, 15, 16, 17, 31, 32, 40] {
            strings.push(vec![0; length]);
            for position in 0..length {
                let mut string = vec![0; length];
                string[position] = 1;
                strings.push(string);
            }
        }
        let vector = string_vector(&strings);
        let batch = Strings::batch(&vector);
        let mut hashes = std::collections::HashSet::new();
        for (row, string) in strings.iter().enumerate() {
            let hash = Strings::dictionary_hash(Strings::probe(batch, row));
            assert!(hashes.insert(hash), "{string:?}");
            let target = [&[0; 4], string.as_slice()].concat();
            let key = StringKey::new(string, hash, 0);
            for other in 0..strings.len() {
                let probe = Strings::probe(batch, other);
                assert_eq!(
                    key.matches(probe, Strings::dictionary_hash(probe), &target),
                    other == row
                );
            }
        }
    }
}
