//! Decoding and canonical decomposition of the text that is collated
//! (`collation_normalizer.cpp`).

use roastedduck_common::{Error, Result};

use super::data::Normalization;

/// No character below this has a combining class, and none below 0xC0 a decomposition.
const FIRST_COMBINING_MARK: u32 = 0x300;
const FIRST_DECOMPOSING_CHARACTER: u32 = 0xC0;

// Hangul syllables are decomposed algorithmically.
const HANGUL_S_BASE: u32 = 0xAC00;
const HANGUL_L_BASE: u32 = 0x1100;
const HANGUL_V_BASE: u32 = 0x1161;
const HANGUL_T_BASE: u32 = 0x11A7;
const HANGUL_T_COUNT: u32 = 28;
const HANGUL_N_COUNT: u32 = 21 * HANGUL_T_COUNT;
const HANGUL_S_COUNT: u32 = 19 * HANGUL_N_COUNT;

fn is_hangul_syllable(codepoint: u32) -> bool {
    (HANGUL_S_BASE..HANGUL_S_BASE + HANGUL_S_COUNT).contains(&codepoint)
}

/// What decoded text contains, so that passes over it can be skipped (`TextFlags`).
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct TextFlags {
    /// A Hangul syllable, which is always decomposed.
    pub(super) has_hangul: bool,
    /// A character that can carry a combining class.
    pub(super) has_marks: bool,
}

/// Decodes UTF-8 into code points (`Normalizer::Decode`). Strings read from a file can
/// hold any bytes, so the bytes are checked here.
pub(super) fn decode(bytes: &[u8], text: &mut Vec<u32>) -> Result<TextFlags> {
    text.clear();
    let mut flags = TextFlags::default();
    let mut rest = bytes;
    while let [lead, tail @ ..] = rest {
        let (bits, length) = match lead {
            0x00..=0x7f => (*lead, 0),
            0xc0..=0xdf => (lead & 0x1f, 1),
            0xe0..=0xef => (lead & 0x0f, 2),
            0xf0..=0xf7 => (lead & 0x07, 3),
            _ => return Err(invalid_utf8()),
        };
        let (trail, tail) = tail.split_at_checked(length).ok_or_else(invalid_utf8)?;
        let mut codepoint = u32::from(bits);
        for byte in trail {
            if byte & 0xc0 != 0x80 {
                return Err(invalid_utf8());
            }
            codepoint = (codepoint << 6) | u32::from(byte & 0x3f);
        }
        if codepoint > 0x10_ffff {
            return Err(invalid_utf8());
        }
        flags.has_marks |= codepoint >= 0x80;
        flags.has_hangul |= is_hangul_syllable(codepoint);
        text.push(codepoint);
        rest = tail;
    }
    Ok(flags)
}

fn invalid_utf8() -> Error {
    Error::new(
        roastedduck_common::ErrorKind::DataCorruption,
        "Invalid UTF-8 in collation input",
    )
}

impl Normalization {
    /// `Normalizer::CombiningClass`.
    pub(super) fn combining_class(&self, codepoint: u32) -> u8 {
        if codepoint < FIRST_COMBINING_MARK {
            0
        } else {
            self.combining_classes.get(codepoint)
        }
    }

    /// Whether the combining marks of the text are in canonical order (`Normalizer::IsFCD`).
    pub(super) fn is_fcd(&self, text: &[u32]) -> bool {
        let mut previous_trailing = 0;
        for &codepoint in text {
            let fcd = if codepoint < FIRST_DECOMPOSING_CHARACTER || is_hangul_syllable(codepoint) {
                0
            } else {
                self.fcd.get(codepoint)
            };
            let [leading, trailing] = fcd.to_be_bytes();
            if leading != 0 && previous_trailing > leading {
                return false;
            }
            previous_trailing = trailing;
        }
        true
    }

    /// Replaces the text with its canonical decomposition, NFD (`Normalizer::Decompose`).
    pub(super) fn decompose(&self, text: &mut Vec<u32>) {
        let mut decomposed = Vec::with_capacity(text.len() * 2);
        for &codepoint in text.iter() {
            if is_hangul_syllable(codepoint) {
                push_jamo(codepoint, &mut decomposed);
            } else if let Some(decomposition) = self.decomposition(codepoint) {
                decomposed.extend_from_slice(decomposition);
            } else {
                decomposed.push(codepoint);
            }
        }
        // Put every run of combining marks in canonical order; marks of the same class keep
        // their order.
        let mut start = 0;
        while start < decomposed.len() {
            let marks = decomposed[start..]
                .iter()
                .take_while(|&&codepoint| self.combining_class(codepoint) != 0)
                .count();
            decomposed[start..start + marks].sort_by_key(|&codepoint| self.combining_class(codepoint));
            start += marks + 1;
        }
        *text = decomposed;
    }
}

/// Decomposes Hangul syllables into jamo, which are always collated separately
/// (`Normalizer::DecomposeHangul`).
pub(super) fn decompose_hangul(text: &mut Vec<u32>) {
    let mut decomposed = Vec::with_capacity(text.len() * 3);
    for &codepoint in text.iter() {
        if is_hangul_syllable(codepoint) {
            push_jamo(codepoint, &mut decomposed);
        } else {
            decomposed.push(codepoint);
        }
    }
    *text = decomposed;
}

fn push_jamo(syllable: u32, text: &mut Vec<u32>) {
    let index = syllable - HANGUL_S_BASE;
    text.push(HANGUL_L_BASE + index / HANGUL_N_COUNT);
    text.push(HANGUL_V_BASE + (index % HANGUL_N_COUNT) / HANGUL_T_COUNT);
    let trailing = index % HANGUL_T_COUNT;
    if trailing != 0 {
        text.push(HANGUL_T_BASE + trailing);
    }
}
