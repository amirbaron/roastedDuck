//! The collation tables (`collation_data.hpp`) and their loader (`collation_loader.cpp`).
//! Every unit of `data/collation.bin` is compressed on its own and read the first time a
//! collation needs it.

use std::sync::OnceLock;

use roastedduck_common::{Error, Result};

use super::locales::UNITS;
use super::{CaseFirst, Settings};

static DATA: &[u8] = include_bytes!("../../data/collation.bin");

/// The units that every collation uses.
const ROOT_UNIT: usize = 0;
const NORMALIZATION_UNIT: usize = 1;

/// Where a unit is in `data/collation.bin`.
#[derive(Debug)]
pub(super) struct Unit {
    offset: usize,
    compressed_size: usize,
    size: usize,
}

impl Unit {
    pub(super) const fn new(offset: usize, compressed_size: usize, size: usize) -> Self {
        Self {
            offset,
            compressed_size,
            size,
        }
    }
}

/// `CollationInfo`: a collation, its settings and the unit that holds its tailoring.
#[derive(Debug)]
pub(super) struct Locale {
    pub(super) name: &'static str,
    pub(super) unit: usize,
    pub(super) settings: Settings,
}

impl Locale {
    pub(super) const fn new(name: &'static str, unit: usize) -> Self {
        Self {
            name,
            unit,
            settings: Settings::ROOT,
        }
    }

    #[allow(dead_code, reason = "no collation of the current data changes its strength")]
    pub(super) const fn case_level(mut self) -> Self {
        self.settings.case_level = true;
        self
    }

    pub(super) const fn case_first(mut self, case_first: CaseFirst) -> Self {
        self.settings.case_first = case_first;
        self
    }

    pub(super) const fn alternate_shifted(mut self) -> Self {
        self.settings.alternate_shifted = true;
        self
    }

    pub(super) const fn backward_secondary(mut self) -> Self {
        self.settings.backward_secondary = true;
        self
    }

    pub(super) const fn normalization(mut self) -> Self {
        self.settings.normalization = true;
        self
    }
}

/// A run of collation elements of a table.
#[derive(Clone, Copy, Debug)]
pub(super) struct ElementRange {
    pub(super) offset: u32,
    pub(super) count: u32,
}

/// `CollationEntry`: a character whose elements depend on the characters around it.
#[derive(Debug)]
pub(super) struct Entry {
    /// The elements to use when no context matches.
    pub(super) elements: ElementRange,
    pub(super) context_offset: u32,
    pub(super) context_count: u32,
}

/// `CollationContext`: the characters that have to surround a character.
#[derive(Debug)]
pub(super) struct Context {
    chars_offset: u32,
    chars_length: u32,
    /// Whether the characters precede the character, stored in reverse order; otherwise
    /// they follow it.
    pub(super) is_prefix: bool,
    pub(super) elements: ElementRange,
}

/// `CollationTable`, without the trie, which only the root collation has.
#[derive(Debug)]
pub(super) struct Table {
    /// `(primary << 32) | (secondary << 16) | tertiary`, each weight left-aligned.
    elements: Vec<u64>,
    expansions: Vec<ElementRange>,
    entries: Vec<Entry>,
    contexts: Vec<Context>,
    context_chars: Vec<u32>,
}

impl Table {
    pub(super) fn elements(&self, range: ElementRange) -> &[u64] {
        &self.elements[range.offset as usize..][..range.count as usize]
    }

    pub(super) fn contexts(&self, entry: &Entry) -> &[Context] {
        &self.contexts[entry.context_offset as usize..][..entry.context_count as usize]
    }

    pub(super) fn context_chars(&self, context: &Context) -> &[u32] {
        &self.context_chars[context.chars_offset as usize..][..context.chars_length as usize]
    }

    /// Decodes a trie value: the top two bits are the kind of mapping, the rest an index.
    pub(super) fn mapping(&self, value: u32) -> Mapping<'_> {
        let index = (value & 0x3fff_ffff) as usize;
        match value >> 30 {
            0 => Mapping::None,
            1 => Mapping::Elements(std::slice::from_ref(&self.elements[index])),
            2 => Mapping::Elements(self.elements(self.expansions[index])),
            _ => Mapping::Contexts(&self.entries[index]),
        }
    }
}

/// What a table maps a character to (`CollationTag`).
#[derive(Debug)]
pub(super) enum Mapping<'a> {
    /// No mapping: the weight is computed.
    None,
    Elements(&'a [u64]),
    /// The elements depend on the surrounding characters.
    Contexts(&'a Entry),
}

/// Code points of a block of the trie.
const TRIE_SHIFT: u32 = 6;
/// Code points of a block of the Han ranges.
const HAN_BLOCK_SHIFT: u32 = 8;

/// `CollationRoot`: the collation that every collation falls back to.
#[derive(Debug)]
pub(super) struct Root {
    pub(super) table: Table,
    trie_blocks: Vec<u32>,
    trie_values: Vec<u32>,
    /// Whether the primary weights of a lead byte are compressed in a sort key.
    pub(super) compressible_lead_bytes: [bool; 256],
    /// Han characters are ordered by radical and stroke. The order is stored as runs of
    /// code points; a block has the first and the last run that can contain its code points.
    han_block_lower: Vec<u32>,
    han_block_upper: Vec<u32>,
    han_range_start: Vec<u32>,
    han_range_index: Vec<u32>,
    han_range_length: Vec<u16>,
}

impl Root {
    /// The trie value of a code point (`LookupValue`).
    pub(super) fn value(&self, codepoint: u32) -> u32 {
        let block = self.trie_blocks[(codepoint >> TRIE_SHIFT) as usize];
        self.trie_values[(block + (codepoint & ((1 << TRIE_SHIFT) - 1))) as usize]
    }

    /// The position of a Han character in radical and stroke order (`GetHanIndex`).
    pub(super) fn han_index(&self, codepoint: u32) -> Option<u32> {
        let block = (codepoint >> HAN_BLOCK_SHIFT) as usize;
        let lower = self.han_block_lower[block] as usize;
        let upper = self.han_block_upper[block] as usize;
        let runs = self.han_range_start.get(lower..upper)?;
        let run = lower + runs.partition_point(|&start| start <= codepoint).checked_sub(1)?;
        let position = codepoint - self.han_range_start[run];
        (position < u32::from(self.han_range_length[run])).then(|| self.han_range_index[run] + position)
    }
}

/// `CollationTailoring`: what a locale changes about the root collation.
#[derive(Debug)]
pub(super) struct Tailoring {
    pub(super) table: Table,
    /// The tailored code points, sorted.
    pub(super) codepoints: Vec<u32>,
    /// The trie value of every tailored code point.
    pub(super) values: Vec<u32>,
    /// The permutation of the primary lead bytes, if the locale reorders scripts.
    pub(super) reorder: Option<Box<[u8; 256]>>,
}

/// `CollationNormalization`: the canonical decompositions and combining classes, as sorted
/// tables.
#[derive(Debug)]
pub(super) struct Normalization {
    decomposition_chars: Vec<u32>,
    decomposition_codepoints: Vec<u32>,
    decomposition_offsets: Vec<u32>,
    decomposition_lengths: Vec<u8>,
    pub(super) combining_classes: RangeMap<u8>,
    /// The combining classes of the first and the last character of the decomposition.
    pub(super) fcd: RangeMap<u16>,
}

impl Normalization {
    /// The canonical decomposition of a code point, if it has one (`GetDecomposition`).
    pub(super) fn decomposition(&self, codepoint: u32) -> Option<&[u32]> {
        let index = self.decomposition_codepoints.binary_search(&codepoint).ok()?;
        let offset = self.decomposition_offsets[index] as usize;
        let length = usize::from(self.decomposition_lengths[index]);
        Some(&self.decomposition_chars[offset..offset + length])
    }
}

/// Values of sorted, disjoint ranges of code points.
#[derive(Debug)]
pub(super) struct RangeMap<T> {
    starts: Vec<u32>,
    ends: Vec<u32>,
    values: Vec<T>,
}

impl<T: Copy + Default> RangeMap<T> {
    /// The value of the range that contains the code point, or zero.
    pub(super) fn get(&self, codepoint: u32) -> T {
        let index = self.ends.partition_point(|&end| end < codepoint);
        if self.starts.get(index).is_some_and(|&start| start <= codepoint) {
            self.values[index]
        } else {
            T::default()
        }
    }
}

/// `UnitReader`: the arrays of a decompressed unit, which starts with their lengths.
struct UnitReader {
    bytes: Vec<u8>,
    array: usize,
    position: usize,
}

impl UnitReader {
    fn new(unit: usize, array_count: usize) -> Result<Self> {
        let unit = &UNITS[unit];
        let mut bytes = vec![0; unit.size];
        let read = roastedduck_zstd::decompress(&mut bytes, &DATA[unit.offset..][..unit.compressed_size])
            .map_err(|error| {
                Error::internal(format!(
                    "Failed to decompress the collation data: {}",
                    error.name()
                ))
            })?;
        if read != unit.size {
            return Err(corrupt());
        }
        Ok(Self {
            bytes,
            array: 0,
            position: (array_count * 4).next_multiple_of(8),
        })
    }

    /// The next array, whose elements take `N` bytes.
    fn read<const N: usize, T>(&mut self, element: impl Fn(&[u8; N]) -> T) -> Result<Vec<T>> {
        let count = u32_at(&self.bytes, self.array * 4) as usize;
        let end = self.position + count * N;
        let bytes = self.bytes.get(self.position..end).ok_or_else(corrupt)?;
        self.array += 1;
        self.position = end;
        Ok(bytes.as_chunks::<N>().0.iter().map(element).collect())
    }

    fn read_u8(&mut self) -> Result<Vec<u8>> {
        self.read(|&[byte]: &[u8; 1]| byte)
    }

    fn read_u16(&mut self) -> Result<Vec<u16>> {
        self.read(|&bytes| u16::from_le_bytes(bytes))
    }

    fn read_u32(&mut self) -> Result<Vec<u32>> {
        self.read(|&bytes| u32::from_le_bytes(bytes))
    }

    fn read_elements(&mut self) -> Result<Vec<u64>> {
        self.read(|&bytes| u64::from_le_bytes(bytes))
    }

    /// The arrays that follow the elements (and the trie of the root) in every table.
    fn read_table(&mut self, elements: Vec<u64>) -> Result<Table> {
        let range = |bytes: &[u8], field: usize| ElementRange {
            offset: u32_at(bytes, field * 4),
            count: u32_at(bytes, field * 4 + 4),
        };
        Ok(Table {
            elements,
            expansions: self.read(|bytes: &[u8; 8]| range(bytes, 0))?,
            entries: self.read(|bytes: &[u8; 16]| Entry {
                elements: range(bytes, 0),
                context_offset: u32_at(bytes, 8),
                context_count: u32_at(bytes, 12),
            })?,
            contexts: self.read(|bytes: &[u8; 20]| Context {
                chars_offset: u32_at(bytes, 0),
                chars_length: u32_at(bytes, 4),
                is_prefix: u32_at(bytes, 8) != 0,
                elements: range(bytes, 3),
            })?,
            context_chars: self.read_u32()?,
        })
    }
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    let mut value = [0; 4];
    value.copy_from_slice(&bytes[offset..offset + 4]);
    u32::from_le_bytes(value)
}

fn corrupt() -> Error {
    Error::internal("Collation data is corrupt")
}

/// The value of `cell`, computed by `load` the first time.
fn load_once<T>(cell: &'static OnceLock<Result<T>>, load: impl FnOnce() -> Result<T>) -> Result<&'static T> {
    cell.get_or_init(load).as_ref().map_err(Clone::clone)
}

/// `GetCollationRoot`.
pub(super) fn root() -> Result<&'static Root> {
    static ROOT: OnceLock<Result<Root>> = OnceLock::new();
    load_once(&ROOT, || {
        let mut reader = UnitReader::new(ROOT_UNIT, 13)?;
        let elements = reader.read_elements()?;
        let trie_blocks = reader.read_u32()?;
        let trie_values = reader.read_u32()?;
        let table = reader.read_table(elements)?;
        let han_block_lower = reader.read_u32()?;
        let han_block_upper = reader.read_u32()?;
        let han_range_start = reader.read_u32()?;
        let han_range_index = reader.read_u32()?;
        let han_range_length = reader.read_u16()?;
        let compressible: [u8; 256] = reader.read_u8()?.try_into().map_err(|_| corrupt())?;
        Ok(Root {
            table,
            trie_blocks,
            trie_values,
            compressible_lead_bytes: compressible.map(|byte| byte != 0),
            han_block_lower,
            han_block_upper,
            han_range_start,
            han_range_index,
            han_range_length,
        })
    })
}

/// `GetCollationNormalization`.
pub(super) fn normalization() -> Result<&'static Normalization> {
    static NORMALIZATION: OnceLock<Result<Normalization>> = OnceLock::new();
    load_once(&NORMALIZATION, || {
        let mut reader = UnitReader::new(NORMALIZATION_UNIT, 10)?;
        let decomposition_chars = reader.read_u32()?;
        let decomposition_codepoints = reader.read_u32()?;
        let decomposition_offsets = reader.read_u32()?;
        let class_starts = reader.read_u32()?;
        let class_ends = reader.read_u32()?;
        let fcd_starts = reader.read_u32()?;
        let fcd_ends = reader.read_u32()?;
        let fcd_values = reader.read_u16()?;
        let decomposition_lengths = reader.read_u8()?;
        let class_values = reader.read_u8()?;
        Ok(Normalization {
            decomposition_chars,
            decomposition_codepoints,
            decomposition_offsets,
            decomposition_lengths,
            combining_classes: RangeMap {
                starts: class_starts,
                ends: class_ends,
                values: class_values,
            },
            fcd: RangeMap {
                starts: fcd_starts,
                ends: fcd_ends,
                values: fcd_values,
            },
        })
    })
}

/// `GetCollationTailoring`.
pub(super) fn tailoring(unit: usize) -> Result<&'static Tailoring> {
    static TAILORINGS: [OnceLock<Result<Tailoring>>; UNITS.len()] = [const { OnceLock::new() }; UNITS.len()];
    load_once(&TAILORINGS[unit], || {
        let mut reader = UnitReader::new(unit, 8)?;
        let elements = reader.read_elements()?;
        let table = reader.read_table(elements)?;
        let codepoints = reader.read_u32()?;
        let values = reader.read_u32()?;
        let reorder = reader.read_u8()?;
        Ok(Tailoring {
            table,
            codepoints,
            values,
            reorder: if reorder.is_empty() {
                None
            } else {
                Some(reorder.try_into().map_err(|_| corrupt())?)
            },
        })
    })
}
