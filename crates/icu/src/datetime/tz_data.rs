//! The time zone data (`tz_data.hpp`, `tz_loader.cpp`): DuckDB's block of the zones, their
//! recurring rules, decompressed the first time it is needed. The block also maps the Windows
//! time zone names, which only `TryCreateWindowsDefault` needs.

#![allow(clippy::expect_used, reason = "the block is part of the program")]

use std::ops::Range;
use std::sync::OnceLock;

/// DuckDB 2.0.1's block, generated from the IANA release 2026f.
const TZ_COMPRESSED: &[u8] = include_bytes!("../../data/tz_data.zst");
const TZ_UNCOMPRESSED_SIZE: usize = 210_013;
/// How many values a rule is stored as.
const RULE_FIELD_COUNT: usize = 11;

/// A pair of offsets, in seconds, that is in effect over some interval of a zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TypeOffset {
    pub raw_offset: i32,
    pub dst_offset: i32,
}

/// A recurring daylight savings rule that applies to a zone after its last transition.
///
/// Days are encoded like the IANA "ON" field: a positive day of the week selects the n-th such
/// day of the month, a negative one the first (positive day) or last (negative day) such day
/// relative to the day of the month.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Rule {
    pub start: RuleBoundary,
    pub end: RuleBoundary,
    pub dst_savings: i32,
}

/// One end of the daylight savings period of a [`Rule`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RuleBoundary {
    pub month: i32,
    pub day: i32,
    pub day_of_week: i32,
    pub time: i32,
    pub time_mode: i32,
}

/// The transitions of a zone. Zones that are aliases of one another share their data.
#[derive(Debug)]
pub(super) struct ZoneData {
    /// The transition times in seconds since the epoch, ascending.
    pub transitions: Box<[i64]>,
    /// The offsets in effect between the transitions, the first of them initially.
    pub type_offsets: Box<[TypeOffset]>,
    /// For every transition, the index of the offsets that take effect at it.
    pub type_map: Box<[u8]>,
    /// The indexes of the zones sharing this data, including the zone that owns it.
    pub links: Box<[u16]>,
    /// The recurring rule that applies from `final_year` onwards.
    pub final_rule: Option<Rule>,
    pub final_raw: i32,
    pub final_year: i32,
}

/// A time zone identifier.
#[derive(Debug)]
struct Zone {
    name: Range<usize>,
    data_index: usize,
}

/// Everything the time zones are described by.
#[derive(Debug)]
pub(super) struct TzData {
    pool: String,
    /// The zones, sorted by name.
    zones: Vec<Zone>,
    zone_data: Vec<ZoneData>,
}

impl TzData {
    pub fn zone_names(&self) -> impl Iterator<Item = &str> {
        self.zones.iter().map(|zone| &self.pool[zone.name.clone()])
    }

    pub fn zone_name(&self, index: usize) -> &str {
        &self.pool[self.zones[index].name.clone()]
    }

    /// The data of the zone with an identifier.
    pub fn find_zone(&self, id: &str) -> Option<&ZoneData> {
        let index = self
            .zones
            .binary_search_by(|zone| self.pool[zone.name.clone()].cmp(id))
            .ok()?;
        Some(&self.zone_data[self.zones[index].data_index])
    }
}

fn c_string_range(pool: &str, start: usize) -> Range<usize> {
    let length = pool[start..].find('\0').expect("the names end with a NUL");
    start..start + length
}

/// Reads the little endian values of the block.
struct BlockReader<'a> {
    block: &'a [u8],
    position: usize,
}

impl<'a> BlockReader<'a> {
    fn at(block: &'a [u8], position: usize) -> Self {
        Self { block, position }
    }

    fn bytes(&mut self, count: usize) -> &'a [u8] {
        let bytes = &self.block[self.position..self.position + count];
        self.position += count;
        bytes
    }

    fn array<const N: usize, T>(&mut self, count: usize, read: impl Fn([u8; N]) -> T) -> Box<[T]> {
        let (values, _) = self.bytes(count * N).as_chunks::<N>();
        values.iter().map(|value| read(*value)).collect()
    }

    fn u32(&mut self) -> usize {
        self.i32() as u32 as usize
    }

    fn i32(&mut self) -> i32 {
        i32::from_le_bytes(self.bytes(4).try_into().expect("four bytes"))
    }

    fn align(&mut self, alignment: usize) {
        self.position = self.position.next_multiple_of(alignment);
    }
}

fn read_rule(values: &[i32; RULE_FIELD_COUNT]) -> Rule {
    let boundary = |values: &[i32]| RuleBoundary {
        month: values[0],
        day: values[1],
        day_of_week: values[2],
        time: values[3],
        time_mode: values[4],
    };
    Rule {
        start: boundary(&values[..5]),
        end: boundary(&values[5..10]),
        dst_savings: values[10],
    }
}

fn read_zone(block: &[u8], position: usize, rules: &[Rule]) -> ZoneData {
    let mut reader = BlockReader::at(block, position);
    let transition_count = reader.u32();
    let type_count = reader.u32();
    let link_count = reader.u32();
    let final_raw = reader.i32();
    let final_year = reader.i32();
    let final_rule = reader.i32();
    ZoneData {
        transitions: reader.array(transition_count, i64::from_le_bytes),
        type_offsets: (0..type_count)
            .map(|_| TypeOffset {
                raw_offset: reader.i32(),
                dst_offset: reader.i32(),
            })
            .collect(),
        links: reader.array(link_count, u16::from_le_bytes),
        type_map: reader.bytes(transition_count).into(),
        final_rule: usize::try_from(final_rule).ok().map(|rule| rules[rule]),
        final_raw,
        final_year,
    }
}

/// Decompresses and reads the block (`Decompress`).
fn read_block() -> TzData {
    let mut block = vec![0; TZ_UNCOMPRESSED_SIZE];
    let size = roastedduck_zstd::decompress(&mut block, TZ_COMPRESSED);
    assert_eq!(size, Ok(TZ_UNCOMPRESSED_SIZE), "the time zone data decompresses");
    let mut reader = BlockReader::at(&block, 0);
    let zone_count = reader.u32();
    let zone_data_count = reader.u32();
    let rule_count = reader.u32();
    let windows_zone_count = reader.u32();
    let pool_size = reader.u32();
    let zone_region_size = reader.u32();

    // the zone data comes first, which the offsets after it are relative to
    let zone_region = reader.position;
    reader.bytes(zone_region_size);
    let data_offsets = reader.array(zone_data_count, u32::from_le_bytes);
    let name_offsets = reader.array(zone_count, u32::from_le_bytes);
    let rules: Vec<Rule> = reader
        .array(rule_count * RULE_FIELD_COUNT, i32::from_le_bytes)
        .as_chunks::<RULE_FIELD_COUNT>()
        .0
        .iter()
        .map(read_rule)
        .collect();
    reader.bytes(windows_zone_count * 3 * size_of::<u32>());
    reader.align(size_of::<u16>());
    let data_indexes = reader.array(zone_count, u16::from_le_bytes);
    let pool = String::from_utf8(reader.bytes(pool_size).to_vec()).expect("the names are ASCII");

    TzData {
        zones: name_offsets
            .iter()
            .zip(&data_indexes)
            .map(|(&name, &data_index)| Zone {
                name: c_string_range(&pool, name as usize),
                data_index: usize::from(data_index),
            })
            .collect(),
        zone_data: data_offsets
            .iter()
            .map(|&offset| read_zone(&block, zone_region + offset as usize, &rules))
            .collect(),
        pool,
    }
}

/// The time zone data, decompressed on first use (`GetTZData`).
pub(super) fn tz_data() -> &'static TzData {
    static DATA: OnceLock<TzData> = OnceLock::new();
    DATA.get_or_init(read_block)
}
