//! The strings of a dictionary segment and their indexes while it is compressed (DuckDB's
//! `PrimitiveDictionary<string_t>` and the `string_map_t` of `dictionary_compression.cpp`).

use roastedduck_common::hash::hash_bytes;

/// An entry of the hash table: the low half of the string's hash and its index plus one
/// (0 = free).
#[derive(Clone, Copy, Debug, Default)]
struct Slot {
    hash: u32,
    entry: u32,
}

/// Numbers strings in the order they are inserted. The bytes of all strings lie one after
/// another in one buffer. Holds at most `maximum_size` strings; once another one was
/// refused, inserts are ignored until the map is cleared.
#[derive(Debug)]
pub(super) struct StringMap {
    /// Linear probing; the size is a power of two and at most half of the slots are used.
    slots: Vec<Slot>,
    bytes: Vec<u8>,
    /// Where each string ends in `bytes`.
    ends: Vec<usize>,
    maximum_size: usize,
    full: bool,
}

impl StringMap {
    const INITIAL_SLOTS: usize = 64;

    pub(super) fn new(maximum_size: usize) -> Self {
        Self {
            slots: vec![Slot::default(); Self::INITIAL_SLOTS],
            bytes: Vec::new(),
            ends: Vec::new(),
            maximum_size,
            full: false,
        }
    }

    /// The index of `string`.
    pub(super) fn lookup(&self, string: &[u8]) -> Option<u32> {
        self.find(string, hash_bytes(string) as u32).ok()
    }

    /// Adds `string` unless the map holds it or is full.
    pub(super) fn insert(&mut self, string: &[u8]) {
        if self.full {
            return;
        }
        let hash = hash_bytes(string) as u32;
        let Err(slot) = self.find(string, hash) else {
            return;
        };
        if self.ends.len() >= self.maximum_size {
            self.full = true;
            return;
        }
        self.bytes.extend_from_slice(string);
        self.ends.push(self.bytes.len());
        self.slots[slot] = Slot {
            hash,
            entry: self.ends.len() as u32,
        };
        if self.ends.len() * 2 > self.slots.len() {
            self.grow();
        }
    }

    pub(super) fn clear(&mut self) {
        self.slots.fill(Slot::default());
        self.bytes.clear();
        self.ends.clear();
        self.full = false;
    }

    /// The index of `string`, or the free slot it belongs in.
    fn find(&self, string: &[u8], hash: u32) -> Result<u32, usize> {
        let mask = self.slots.len() - 1;
        let mut position = hash as usize & mask;
        loop {
            let slot = self.slots[position];
            if slot.entry == 0 {
                return Err(position);
            }
            let index = slot.entry - 1;
            if slot.hash == hash && self.string(index as usize) == string {
                return Ok(index);
            }
            position = (position + 1) & mask;
        }
    }

    fn string(&self, index: usize) -> &[u8] {
        let start = if index == 0 { 0 } else { self.ends[index - 1] };
        &self.bytes[start..self.ends[index]]
    }

    fn grow(&mut self) {
        let mut slots = vec![Slot::default(); self.slots.len() * 2];
        let mask = slots.len() - 1;
        for slot in self.slots.iter().filter(|slot| slot.entry != 0) {
            let mut position = slot.hash as usize & mask;
            while slots[position].entry != 0 {
                position = (position + 1) & mask;
            }
            slots[position] = *slot;
        }
        self.slots = slots;
    }
}

#[cfg(test)]
mod tests {
    use super::StringMap;

    #[test]
    fn numbers_strings_until_it_is_full() {
        let mut map = StringMap::new(1000);
        for round in 0..2 {
            for number in 0..1000u32 {
                let string = format!(
                    "{round} {}",
                    "x".repeat(number as usize % 50) + &number.to_string()
                );
                assert_eq!(map.lookup(string.as_bytes()), None);
                map.insert(string.as_bytes());
                map.insert(string.as_bytes());
                assert_eq!(map.lookup(string.as_bytes()), Some(number));
            }
            map.insert(b"one more");
            assert_eq!(map.lookup(b"one more"), None);
            assert_eq!(map.lookup(format!("{round} 0").as_bytes()), Some(0));
            map.clear();
            assert_eq!(map.lookup(format!("{round} 0").as_bytes()), None);
        }
        map.insert(b"");
        assert_eq!(map.lookup(b""), Some(0));
    }
}
