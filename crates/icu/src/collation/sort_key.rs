//! Writing collation elements as a sort key (`WriteSortKey` of `collation_collator.cpp`).
//! The levels are written one after another, each a sequence of weights without zero
//! bytes; runs of the common weight are compressed.

use super::data::Root;
use super::{CaseFirst, Settings, Strength};
use crate::collation::locales::VARIABLE_TOPS;

const LEVEL_SEPARATOR_BYTE: u8 = 0x01;
const MERGE_SEPARATOR_BYTE: u8 = 0x02;
const MERGE_SEPARATOR_PRIMARY: u32 = 0x0200_0000;
const PRIMARY_COMPRESSION_LOW_BYTE: u8 = 0x03;
const PRIMARY_COMPRESSION_HIGH_BYTE: u8 = 0xFF;

pub(super) const COMMON_WEIGHT: u32 = 0x0500;
const NO_CE_PRIMARY: u32 = 1;
const NO_CE_WEIGHT: u32 = 0x0100;
/// The sentinel element that terminates the levels.
pub(super) const NO_CE: u64 =
    ((NO_CE_PRIMARY as u64) << 32) | ((NO_CE_WEIGHT as u64) << 16) | NO_CE_WEIGHT as u64;

const CASE_MASK: u32 = 0xC000;
const ONLY_TERTIARY_MASK: u32 = 0x3F3F;
const CASE_AND_TERTIARY_MASK: u32 = CASE_MASK | ONLY_TERTIARY_MASK;

/// How runs of the common weight of a level are compressed: a run is written as a byte
/// that counts up from `low` when a smaller weight follows it and down from `high` when a
/// greater one does.
struct CommonWeights {
    low: u8,
    middle: u8,
    high: u8,
    max_count: u32,
    step: u8,
}

impl CommonWeights {
    const fn new(low: u8, half_width: u8) -> Self {
        Self {
            low,
            middle: low + half_width,
            high: low + 2 * half_width,
            max_count: half_width as u32 + 1,
            step: 1,
        }
    }

    /// Ends a run of `count` common weights.
    #[inline]
    fn flush(&self, count: &mut u32, followed_by_smaller: bool, bytes: &mut Vec<u8>) {
        let Some(mut rest) = std::mem::take(count).checked_sub(1) else {
            return;
        };
        while rest >= self.max_count {
            bytes.push(self.middle);
            rest -= self.max_count;
        }
        let offset = rest as u8 * self.step;
        bytes.push(if followed_by_smaller {
            self.low + offset
        } else {
            self.high - offset
        });
    }
}

const SECONDARY: CommonWeights = CommonWeights::new(0x05, 0x20);
const TERTIARY: CommonWeights = CommonWeights::new(0x05, 0x60);
const TERTIARY_LOWER_FIRST: CommonWeights = CommonWeights::new(0x05, 0x20);
const TERTIARY_UPPER_FIRST: CommonWeights = CommonWeights::new(0x85, 0x20);
const QUATERNARY: CommonWeights = CommonWeights::new(0x1C, 0x70);
/// Shifted primaries are kept out of the common weights of the quaternary level.
const QUATERNARY_SHIFTED_LIMIT_BYTE: u8 = QUATERNARY.low - 1;
/// The case level is written in nibbles: 1 to 13 are common weights, 14 is mixed case and
/// 15 is upper case.
const CASE_LOWER_FIRST: CommonWeights = CommonWeights {
    low: 1 << 4,
    middle: 7 << 4,
    high: 13 << 4,
    max_count: 7,
    step: 1 << 4,
};
/// 3 to 15 are common weights, 2 is mixed case and 1 is upper case.
const CASE_UPPER_FIRST: CommonWeights = CommonWeights {
    low: 3 << 4,
    middle: 3 << 4,
    high: 15 << 4,
    max_count: 13,
    step: 1 << 4,
};

/// Appends a 16-bit weight without a trailing zero byte.
#[inline]
fn push_weight16(weight: u32, bytes: &mut Vec<u8>) {
    let [.., high, low] = weight.to_be_bytes();
    bytes.push(high);
    if low != 0 {
        bytes.push(low);
    }
}

/// Everything but the last byte, which terminates a level.
fn without_terminator(level: &[u8]) -> &[u8] {
    level.split_last().map_or(&[], |(_, level)| level)
}

/// The primary level, written straight into the sort key.
pub(super) struct PrimaryLevel<'a> {
    root: &'a Root,
    /// The lead byte permutation of a locale that reorders scripts.
    reorder: Option<&'a [u8; 256]>,
    /// The last weight that is being compressed, or 0.
    previous: u32,
}

impl<'a> PrimaryLevel<'a> {
    pub(super) fn new(root: &'a Root, reorder: Option<&'a [u8; 256]>) -> Self {
        Self {
            root,
            reorder,
            previous: 0,
        }
    }

    #[inline]
    fn reorder(&self, primary: u32) -> u32 {
        match self.reorder {
            Some(table) => {
                let [lead, rest @ ..] = primary.to_be_bytes();
                u32::from_be_bytes([table[usize::from(lead)], rest[0], rest[1], rest[2]])
            }
            None => primary,
        }
    }

    #[inline]
    fn push(&mut self, primary: u32, key: &mut Vec<u8>) {
        if primary <= NO_CE_PRIMARY {
            return;
        }
        // The weight before reordering tells whether it can be compressed.
        let compressible = self.root.compressible_lead_bytes[(primary >> 24) as usize];
        let primary = self.reorder(primary);
        let [lead, second, third, fourth] = primary.to_be_bytes();
        if !compressible || primary >> 24 != self.previous >> 24 {
            if self.previous != 0 {
                if primary >= self.previous {
                    key.push(PRIMARY_COMPRESSION_HIGH_BYTE);
                } else if lead > MERGE_SEPARATOR_BYTE {
                    // (There is no terminator at the end of a merged segment.)
                    key.push(PRIMARY_COMPRESSION_LOW_BYTE);
                }
            }
            key.push(lead);
            self.previous = if compressible { primary } else { 0 };
        }
        if second != 0 {
            key.push(second);
            if third != 0 {
                key.push(third);
                if fourth != 0 {
                    key.push(fourth);
                }
            }
        }
    }
}

/// The bytes of the levels after the primary level, reused across strings.
#[derive(Debug, Default)]
pub(super) struct Levels {
    secondaries: Vec<u8>,
    cases: Vec<u8>,
    tertiaries: Vec<u8>,
    quaternaries: Vec<u8>,
}

impl Levels {
    fn clear(&mut self) {
        self.secondaries.clear();
        self.cases.clear();
        self.tertiaries.clear();
        self.quaternaries.clear();
    }
}

/// The tertiary weight with inverted case bits, so that upper case sorts first.
#[inline]
fn upper_first_tertiary(lower: u32, tertiary: u32) -> u32 {
    if tertiary <= NO_CE_WEIGHT {
        // Separators are unchanged.
        tertiary
    } else if lower > 0xFFFF {
        // Invert the case bits of primary and secondary elements.
        let tertiary = tertiary ^ CASE_MASK;
        if tertiary < u32::from(TERTIARY_UPPER_FIRST.high) << 8 {
            tertiary - 0x4000
        } else {
            tertiary
        }
    } else {
        // Keep the upper case bits of tertiary elements.
        tertiary + 0x4000
    }
}

/// Writes the sort key of the settings almost every collation has: tertiary strength, no
/// case level, nothing shifted (`WriteSimpleSortKey`).
pub(super) struct SimpleWriter<'a, const UPPER_FIRST: bool> {
    primaries: PrimaryLevel<'a>,
    key: &'a mut Vec<u8>,
    levels: &'a mut Levels,
    common_secondaries: u32,
    common_tertiaries: u32,
}

impl<'a, const UPPER_FIRST: bool> SimpleWriter<'a, UPPER_FIRST> {
    pub(super) fn new(primaries: PrimaryLevel<'a>, key: &'a mut Vec<u8>, levels: &'a mut Levels) -> Self {
        key.clear();
        levels.clear();
        Self {
            primaries,
            key,
            levels,
            common_secondaries: 0,
            common_tertiaries: 0,
        }
    }

    #[inline]
    pub(super) fn push(&mut self, element: u64) {
        self.primaries.push((element >> 32) as u32, self.key);

        let lower = element as u32;
        if lower == 0 {
            return;
        }
        let secondary = lower >> 16;
        if secondary == COMMON_WEIGHT {
            self.common_secondaries += 1;
        } else if secondary != 0 {
            SECONDARY.flush(
                &mut self.common_secondaries,
                secondary < COMMON_WEIGHT,
                &mut self.levels.secondaries,
            );
            push_weight16(secondary, &mut self.levels.secondaries);
        }

        if UPPER_FIRST {
            // The case bits are part of the tertiary weight.
            let tertiary = lower & CASE_AND_TERTIARY_MASK;
            if tertiary == COMMON_WEIGHT {
                self.common_tertiaries += 1;
                return;
            }
            let tertiary = upper_first_tertiary(lower, tertiary);
            TERTIARY_UPPER_FIRST.flush(
                &mut self.common_tertiaries,
                tertiary < u32::from(TERTIARY_UPPER_FIRST.low) << 8,
                &mut self.levels.tertiaries,
            );
            push_weight16(tertiary, &mut self.levels.tertiaries);
        } else {
            let tertiary = lower & ONLY_TERTIARY_MASK;
            if tertiary == COMMON_WEIGHT {
                self.common_tertiaries += 1;
                return;
            }
            push_tertiary(tertiary, &mut self.common_tertiaries, &mut self.levels.tertiaries);
        }
    }

    /// Terminates the levels and adds them to the key.
    pub(super) fn finish(mut self) {
        self.push(NO_CE);
        self.key.push(LEVEL_SEPARATOR_BYTE);
        self.key
            .extend_from_slice(without_terminator(&self.levels.secondaries));
        self.key.push(LEVEL_SEPARATOR_BYTE);
        self.key
            .extend_from_slice(without_terminator(&self.levels.tertiaries));
    }
}

/// Writes a tertiary weight without case bits: lead bytes 06 to 3F move to C6 to FF.
#[inline]
fn push_tertiary(tertiary: u32, common: &mut u32, bytes: &mut Vec<u8>) {
    TERTIARY.flush(common, tertiary < COMMON_WEIGHT, bytes);
    let offset = if tertiary > COMMON_WEIGHT { 0xC000 } else { 0 };
    push_weight16(tertiary + offset, bytes);
}

/// The secondary level of a collation that compares it backwards. Weights are reversed
/// within the segments that merge separators delimit.
#[derive(Default)]
struct BackwardSecondaries {
    common: u32,
    previous: u32,
    segment_start: usize,
}

impl BackwardSecondaries {
    fn push(&mut self, primary: u32, secondary: u32, bytes: &mut Vec<u8>) {
        if secondary == COMMON_WEIGHT && primary != MERGE_SEPARATOR_PRIMARY {
            self.common += 1;
            return;
        }
        if let Some(rest) = std::mem::take(&mut self.common).checked_sub(1) {
            // The level is reversed below, so the last byte of the run comes first.
            let remainder = (rest % SECONDARY.max_count) as u8;
            bytes.push(if self.previous < COMMON_WEIGHT {
                SECONDARY.low + remainder
            } else {
                SECONDARY.high - remainder
            });
            bytes.extend((0..rest / SECONDARY.max_count).map(|_| SECONDARY.middle));
        }
        if primary > 0 && primary <= MERGE_SEPARATOR_PRIMARY {
            bytes[self.segment_start..].reverse();
            bytes.push(if primary == NO_CE_PRIMARY {
                LEVEL_SEPARATOR_BYTE
            } else {
                MERGE_SEPARATOR_BYTE
            });
            self.previous = 0;
            self.segment_start = bytes.len();
        } else {
            let [.., high, low] = secondary.to_be_bytes();
            if low != 0 {
                bytes.push(low);
            }
            bytes.push(high);
            self.previous = secondary;
        }
    }
}

/// Writes the sort key of elements, which the sentinel terminates, for any settings
/// (`WriteSortKey`).
pub(super) fn write_sort_key(
    elements: &[u64],
    settings: &Settings,
    mut primaries: PrimaryLevel<'_>,
    key: &mut Vec<u8>,
    levels: &mut Levels,
) {
    key.clear();
    levels.clear();
    let has_secondaries = settings.strength >= Strength::Secondary;
    let has_tertiaries = settings.strength >= Strength::Tertiary;
    let has_quaternaries = settings.strength >= Strength::Quaternary;
    let upper_first = settings.case_first == CaseFirst::Upper;
    // The case bits stay in the tertiary weight when they are ordered without a level of
    // their own.
    let case_in_tertiaries = settings.case_first != CaseFirst::Default && !settings.case_level;
    // Primary weights between the merge separator and this are shifted.
    let variable_end = if settings.alternate_shifted {
        VARIABLE_TOPS[settings.max_variable as usize] + 1
    } else {
        0
    };
    let is_variable = |primary| primary < variable_end && primary > MERGE_SEPARATOR_PRIMARY;

    let mut common_secondaries = 0;
    let mut backward_secondaries = BackwardSecondaries::default();
    let mut common_cases = 0;
    let mut common_tertiaries = 0;
    let mut common_quaternaries = 0;

    let mut elements = elements.iter().copied();
    while let Some(mut element) = elements.next() {
        let mut primary = (element >> 32) as u32;
        if is_variable(primary) {
            // Shift the element to the quaternary level, and ignore the primary ignorables
            // that follow it.
            QUATERNARY.flush(&mut common_quaternaries, true, &mut levels.quaternaries);
            while is_variable(primary) {
                if has_quaternaries {
                    let [lead, rest @ ..] = primaries.reorder(primary).to_be_bytes();
                    if lead >= QUATERNARY_SHIFTED_LIMIT_BYTE {
                        levels.quaternaries.push(QUATERNARY_SHIFTED_LIMIT_BYTE);
                    }
                    levels.quaternaries.push(lead);
                    levels
                        .quaternaries
                        .extend(rest.iter().take_while(|&&byte| byte != 0));
                }
                // (The sentinel has a primary weight.)
                element = elements.find(|element| element >> 32 != 0).unwrap_or(NO_CE);
                primary = (element >> 32) as u32;
            }
        }
        primaries.push(primary, key);

        let lower = element as u32;
        if lower == 0 {
            continue;
        }

        let secondary = lower >> 16;
        if has_secondaries && secondary != 0 {
            if settings.backward_secondary {
                backward_secondaries.push(primary, secondary, &mut levels.secondaries);
            } else if secondary == COMMON_WEIGHT {
                common_secondaries += 1;
            } else {
                SECONDARY.flush(
                    &mut common_secondaries,
                    secondary < COMMON_WEIGHT,
                    &mut levels.secondaries,
                );
                push_weight16(secondary, &mut levels.secondaries);
            }
        }

        let is_case_ignorable = if settings.strength == Strength::Primary {
            primary == 0
        } else {
            lower <= 0xFFFF
        };
        if settings.case_level && !is_case_ignorable {
            // The case bits and the tertiary lead byte.
            let value = (lower >> 8) as u8;
            let is_separator = value <= LEVEL_SEPARATOR_BYTE;
            if value & 0xC0 == 0 && !is_separator {
                common_cases += 1;
            } else if upper_first {
                CASE_UPPER_FIRST.flush(&mut common_cases, true, &mut levels.cases);
                levels.cases.push(if is_separator {
                    value
                } else {
                    (3 - (value >> 6)) << 4
                });
            } else {
                // (A level of only common weights is not written.)
                if !is_separator || !levels.cases.is_empty() {
                    CASE_LOWER_FIRST.flush(&mut common_cases, is_separator, &mut levels.cases);
                }
                levels.cases.push(if is_separator {
                    value
                } else {
                    (13 + (value >> 6)) << 4
                });
            }
        }

        if has_tertiaries {
            if !case_in_tertiaries {
                let tertiary = lower & ONLY_TERTIARY_MASK;
                if tertiary == COMMON_WEIGHT {
                    common_tertiaries += 1;
                } else {
                    push_tertiary(tertiary, &mut common_tertiaries, &mut levels.tertiaries);
                }
            } else {
                let tertiary = lower & CASE_AND_TERTIARY_MASK;
                if tertiary == COMMON_WEIGHT {
                    common_tertiaries += 1;
                } else if upper_first {
                    let tertiary = upper_first_tertiary(lower, tertiary);
                    TERTIARY_UPPER_FIRST.flush(
                        &mut common_tertiaries,
                        tertiary < u32::from(TERTIARY_UPPER_FIRST.low) << 8,
                        &mut levels.tertiaries,
                    );
                    push_weight16(tertiary, &mut levels.tertiaries);
                } else {
                    // Lead bytes 06 to BF move to 46 to FF.
                    TERTIARY_LOWER_FIRST.flush(
                        &mut common_tertiaries,
                        tertiary < COMMON_WEIGHT,
                        &mut levels.tertiaries,
                    );
                    let offset = if tertiary > COMMON_WEIGHT { 0x4000 } else { 0 };
                    push_weight16(tertiary + offset, &mut levels.tertiaries);
                }
            }
        }

        if has_quaternaries {
            let quaternary = lower & 0xFFFF;
            if quaternary & 0xC0 == 0 && quaternary > NO_CE_WEIGHT {
                common_quaternaries += 1;
            } else if quaternary == NO_CE_WEIGHT
                && !settings.alternate_shifted
                && levels.quaternaries.is_empty()
            {
                // Only common weights: nothing needs to be written.
                levels.quaternaries.push(LEVEL_SEPARATOR_BYTE);
            } else {
                let byte = if quaternary == NO_CE_WEIGHT {
                    LEVEL_SEPARATOR_BYTE
                } else {
                    0xFC + ((quaternary >> 6) & 3) as u8
                };
                QUATERNARY.flush(
                    &mut common_quaternaries,
                    byte < QUATERNARY.low,
                    &mut levels.quaternaries,
                );
                levels.quaternaries.push(byte);
            }
        }

        if (lower >> 24) as u8 == LEVEL_SEPARATOR_BYTE {
            // The sentinel.
            break;
        }
    }

    if has_secondaries {
        key.push(LEVEL_SEPARATOR_BYTE);
        key.extend_from_slice(without_terminator(&levels.secondaries));
    }
    if settings.case_level {
        key.push(LEVEL_SEPARATOR_BYTE);
        // The nibbles are written as pairs.
        key.extend(
            without_terminator(&levels.cases)
                .chunks(2)
                .map(|pair| match *pair {
                    [first, second] => first | (second >> 4),
                    _ => pair[0],
                }),
        );
    }
    if has_tertiaries {
        key.push(LEVEL_SEPARATOR_BYTE);
        key.extend_from_slice(without_terminator(&levels.tertiaries));
    }
    if has_quaternaries {
        key.push(LEVEL_SEPARATOR_BYTE);
        key.extend_from_slice(without_terminator(&levels.quaternaries));
    }
}
