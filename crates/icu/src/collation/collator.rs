//! `Collator` of `collation_collator.cpp`.

use roastedduck_common::{Error, Result};

use super::data::{self, Locale, Normalization, Root, Table, Tailoring};
use super::elements::generate;
use super::locales::LOCALES;
use super::normalizer::{decode, decompose_hangul};
use super::sort_key::{Levels, NO_CE, PrimaryLevel, SimpleWriter, write_sort_key};
use super::{CaseFirst, MaxVariable, Settings, Strength};

/// Characters below this can be collated without decomposing the string or searching the
/// tables; none has a combining class.
const FAST_LIMIT: usize = 0x300;

/// The buffers a collator works in, reused across strings (`CollationBuffer`).
#[derive(Debug, Default)]
pub struct SortKeyBuffer {
    text: Vec<u32>,
    elements: Vec<u64>,
    key: Vec<u8>,
    levels: Levels,
}

/// The rules of a locale with an index of the code points it tailors (`TailoredBlocks`).
#[derive(Debug)]
struct TailoringIndex {
    tailoring: &'static Tailoring,
    /// Which blocks of 64 code points have any, as a bitmap that rejects the others.
    blocks: Box<[u64; 0x11_0000 >> 12]>,
    /// Where every block of 256 code points starts in the tailoring's code points.
    bounds: Vec<u32>,
}

impl TailoringIndex {
    fn new(tailoring: &'static Tailoring) -> Self {
        let mut blocks = Box::new([0; 0x11_0000 >> 12]);
        for codepoint in &tailoring.codepoints {
            blocks[(codepoint >> 12) as usize] |= 1 << ((codepoint >> 6) & 63);
        }
        let bounds = (0..=0x11_0000 >> 8)
            .map(|block| {
                tailoring
                    .codepoints
                    .partition_point(|&codepoint| codepoint < block << 8) as u32
            })
            .collect();
        Self {
            tailoring,
            blocks,
            bounds,
        }
    }

    /// The trie value of a code point, if the locale tailors it.
    fn value(&self, codepoint: u32) -> Option<u32> {
        if self.blocks[(codepoint >> 12) as usize] & (1 << ((codepoint >> 6) & 63)) == 0 {
            return None;
        }
        let block = (codepoint >> 8) as usize;
        let start = self.bounds[block] as usize;
        let codepoints = &self.tailoring.codepoints[start..self.bounds[block + 1] as usize];
        let index = codepoints.binary_search(&codepoint).ok()?;
        Some(self.tailoring.values[start + index])
    }
}

/// Writes the sort keys of a collation. A collator is immutable and shared by the threads
/// that use it; the buffers are the caller's.
#[derive(Debug)]
pub struct Collator {
    settings: Settings,
    pub(super) root: &'static Root,
    pub(super) normalization: &'static Normalization,
    /// `None` for a collation without rules of its own.
    tailoring: Option<TailoringIndex>,
    /// The element and the expansion of every character below [`FAST_LIMIT`]. The element
    /// is 0 when the character needs the general path, the expansion when it has only one.
    fast_elements: Box<[[u64; 2]; FAST_LIMIT]>,
    /// Whether [`SimpleWriter`] writes the keys.
    simple_settings: bool,
}

impl Collator {
    /// The collator of a collation such as "de" or "fr_ca"; the root collation if there is
    /// none with the name.
    pub fn new(collation: &str) -> Result<Self> {
        let locale = find_locale(&collation.to_ascii_lowercase());
        Self::with_settings(locale, locale.map_or(Settings::ROOT, |locale| locale.settings))
    }

    /// The collator of a BCP 47 language tag such as "sv-SE" or "en-u-ka-shifted"
    /// (`Collator::FromLanguageTag`).
    pub fn from_language_tag(tag: &str) -> Result<Self> {
        // Subtags are case-insensitive, and "_" separates them as well.
        let lower = tag.to_ascii_lowercase().replace('_', "-");
        // (DuckDB's `StringUtil::Split` has no empty part after a trailing separator.)
        let mut subtags: Vec<&str> = lower.strip_suffix('-').unwrap_or(&lower).split('-').collect();
        if lower.is_empty() {
            subtags.clear();
        }
        let is_valid = |subtag: &&str| {
            (1..=8).contains(&subtag.len()) && subtag.bytes().all(|byte| byte.is_ascii_alphanumeric())
        };
        if !subtags.iter().all(is_valid) {
            return Err(Error::invalid_input(format!("Invalid collation \"{tag}\"")));
        }
        // The language, script, region and variants come before the first singleton.
        let locale_end = subtags
            .iter()
            .position(|subtag| subtag.len() == 1)
            .unwrap_or(subtags.len());
        // A locale without a collation of its own uses the one of its language, as "sv_se"
        // uses "sv".
        let locale = (1..=locale_end)
            .rev()
            .find_map(|count| find_locale(&subtags[..count].join("_")));
        let mut settings = locale.map_or(Settings::ROOT, |locale| locale.settings);
        let mut rest = &subtags[locale_end..];
        while let [singleton, tail @ ..] = rest {
            // The rest of a tag after "x" is for private use.
            if *singleton == "x" {
                break;
            }
            let end = tail
                .iter()
                .position(|subtag| subtag.len() == 1)
                .unwrap_or(tail.len());
            let (extension, tail) = tail.split_at(end);
            if *singleton == "u" {
                apply_keywords(tag, extension, &mut settings)?;
            }
            rest = tail;
        }
        Self::with_settings(locale, settings)
    }

    fn with_settings(locale: Option<&'static Locale>, settings: Settings) -> Result<Self> {
        let root = data::root()?;
        let tailoring = locale
            .map(|locale| data::tailoring(locale.unit))
            .transpose()?
            .map(TailoringIndex::new);
        let mut collator = Self {
            settings,
            root,
            normalization: data::normalization()?,
            tailoring,
            fast_elements: Box::new([[0; 2]; FAST_LIMIT]),
            simple_settings: settings.strength == Strength::Tertiary
                && !settings.case_level
                && settings.case_first != CaseFirst::Lower
                && !settings.alternate_shifted
                && !settings.backward_secondary,
        };
        for codepoint in 0..FAST_LIMIT {
            let (table, value) = collator.lookup(codepoint as u32);
            if let data::Mapping::Elements(elements) = table.mapping(value) {
                collator.fast_elements[codepoint] = match *elements {
                    [element] => [element, 0],
                    [element, expansion] => [element, expansion],
                    _ => [0; 2],
                };
            }
        }
        Ok(collator)
    }

    /// The names of all collations, sorted.
    pub fn collations() -> impl Iterator<Item = &'static str> {
        LOCALES.iter().map(|locale| locale.name)
    }

    /// The table that maps a code point and its value there.
    pub(super) fn lookup(&self, codepoint: u32) -> (&'static Table, u32) {
        if let Some(index) = &self.tailoring
            && let Some(value) = index.value(codepoint)
        {
            (&index.tailoring.table, value)
        } else {
            (&self.root.table, self.root.value(codepoint))
        }
    }

    /// The element and the expansion (or 0) of a character that has the same elements
    /// whatever surrounds it, if it is one of the first [`FAST_LIMIT`].
    #[inline]
    pub(super) fn fast_elements(&self, codepoint: u32) -> Option<[u64; 2]> {
        self.fast_elements
            .get(codepoint as usize)
            .copied()
            .filter(|[element, _]| *element != 0)
    }

    /// Calls `push` with the elements of a string of simple characters. Returns `false`
    /// at the first character that needs the general path.
    #[inline]
    fn for_each_fast_element(&self, text: &[u8], mut push: impl FnMut(u64)) -> bool {
        let mut rest = text;
        loop {
            let codepoint = match rest {
                [] => return true,
                [byte @ 0..=0x7f, tail @ ..] => {
                    rest = tail;
                    u32::from(*byte)
                }
                [lead @ 0xc0..=0xdf, trail @ 0x80..=0xbf, tail @ ..] => {
                    rest = tail;
                    (u32::from(lead & 0x1f) << 6) | u32::from(trail & 0x3f)
                }
                _ => return false,
            };
            let Some([element, expansion]) = self.fast_elements(codepoint) else {
                return false;
            };
            push(element);
            if expansion != 0 {
                push(expansion);
            }
        }
    }

    /// The sort key of a UTF-8 string, without a terminating null byte
    /// (`Collator::GetSortKey`).
    pub fn sort_key<'b>(&self, text: &[u8], buffer: &'b mut SortKeyBuffer) -> Result<&'b [u8]> {
        let written = if !self.simple_settings {
            self.write_fast_elements(text, buffer)
        } else if self.settings.case_first == CaseFirst::Upper {
            self.write_fast_key::<true>(text, buffer)
        } else {
            self.write_fast_key::<false>(text, buffer)
        };
        if !written {
            self.write_general_key(text, buffer)?;
        }
        Ok(&buffer.key)
    }

    fn primary_level(&self) -> PrimaryLevel<'_> {
        let reorder = self
            .tailoring
            .as_ref()
            .and_then(|index| index.tailoring.reorder.as_deref());
        PrimaryLevel::new(self.root, reorder)
    }

    /// `GetFastSortKey`.
    fn write_fast_key<const UPPER_FIRST: bool>(&self, text: &[u8], buffer: &mut SortKeyBuffer) -> bool {
        let mut writer =
            SimpleWriter::<UPPER_FIRST>::new(self.primary_level(), &mut buffer.key, &mut buffer.levels);
        if !self.for_each_fast_element(text, |element| writer.push(element)) {
            return false;
        }
        writer.finish();
        true
    }

    /// The characters are simple but the settings are not (`GetFastElements`).
    fn write_fast_elements(&self, text: &[u8], buffer: &mut SortKeyBuffer) -> bool {
        buffer.elements.clear();
        if !self.for_each_fast_element(text, |element| buffer.elements.push(element)) {
            return false;
        }
        buffer.elements.push(NO_CE);
        self.write_elements(buffer);
        true
    }

    fn write_general_key(&self, text: &[u8], buffer: &mut SortKeyBuffer) -> Result<()> {
        let flags = decode(text, &mut buffer.text)?;
        if self.settings.normalization && flags.has_marks && !self.normalization.is_fcd(&buffer.text) {
            self.normalization.decompose(&mut buffer.text);
        } else if flags.has_hangul {
            decompose_hangul(&mut buffer.text);
        }
        buffer.elements.clear();
        generate(self, &mut buffer.text, &mut buffer.elements);
        self.write_elements(buffer);
        Ok(())
    }

    /// Writes the key of `buffer.elements`, which the sentinel terminates.
    fn write_elements(&self, buffer: &mut SortKeyBuffer) {
        let SortKeyBuffer {
            elements,
            key,
            levels,
            ..
        } = buffer;
        let primaries = self.primary_level();
        if !self.simple_settings {
            write_sort_key(elements, &self.settings, primaries, key, levels);
        } else if self.settings.case_first == CaseFirst::Upper {
            write_simple_key::<true>(elements, primaries, key, levels);
        } else {
            write_simple_key::<false>(elements, primaries, key, levels);
        }
    }
}

fn write_simple_key<'a, const UPPER_FIRST: bool>(
    elements: &[u64],
    primaries: PrimaryLevel<'a>,
    key: &'a mut Vec<u8>,
    levels: &'a mut Levels,
) {
    let mut writer = SimpleWriter::<UPPER_FIRST>::new(primaries, key, levels);
    for &element in elements.iter().take_while(|&&element| element != NO_CE) {
        writer.push(element);
    }
    writer.finish();
}

/// `FindCollation`.
fn find_locale(collation: &str) -> Option<&'static Locale> {
    let index = LOCALES
        .binary_search_by(|locale| locale.name.cmp(collation))
        .ok()?;
    Some(&LOCALES[index])
}

/// Applies the keywords of the "u" extension of a language tag: attributes, then keys of
/// two characters, each followed by the subtags of its value.
fn apply_keywords(tag: &str, extension: &[&str], settings: &mut Settings) -> Result<()> {
    let mut keys = Vec::new();
    let is_key = |subtag: &&str| subtag.len() == 2;
    let mut rest = &extension[extension
        .iter()
        .position(|subtag| is_key(subtag))
        .unwrap_or(extension.len())..];
    while let [key, tail @ ..] = rest {
        let end = tail
            .iter()
            .position(|subtag| is_key(subtag))
            .unwrap_or(tail.len());
        let (value, tail) = tail.split_at(end);
        // The first value of a repeated key counts.
        if !keys.contains(key) {
            keys.push(*key);
            apply_keyword(tag, key, &value.join("-"), settings)?;
        }
        rest = tail;
    }
    Ok(())
}

/// Applies a keyword that Unicode Technical Standard #35 defines (`ApplyCollationKeyword`).
fn apply_keyword(tag: &str, key: &str, value: &str, settings: &mut Settings) -> Result<()> {
    let invalid = || {
        Error::invalid_input(format!(
            "Invalid value \"{value}\" for the collation keyword \"{key}\" in \"{tag}\""
        ))
    };
    // A keyword without a value is true.
    let name = if value.is_empty() { "true" } else { value };
    let boolean = || match name {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(invalid()),
    };
    match key {
        "ka" => {
            settings.alternate_shifted = match name {
                "shifted" => true,
                "noignore" => false,
                _ => return Err(invalid()),
            };
        }
        "ks" => {
            settings.strength = match name {
                "level1" => Strength::Primary,
                "level2" => Strength::Secondary,
                "level3" => Strength::Tertiary,
                "level4" => Strength::Quaternary,
                "identic" => Strength::Identical,
                _ => return Err(invalid()),
            };
        }
        "kf" => {
            settings.case_first = match name {
                "upper" => CaseFirst::Upper,
                "lower" => CaseFirst::Lower,
                "false" => CaseFirst::Default,
                _ => return Err(invalid()),
            };
        }
        "kv" => {
            settings.max_variable = match name {
                "space" => MaxVariable::Space,
                "punct" => MaxVariable::Punctuation,
                "symbol" => MaxVariable::Symbol,
                "currency" => MaxVariable::Currency,
                _ => return Err(invalid()),
            };
        }
        "kc" => settings.case_level = boolean()?,
        "kb" => settings.backward_secondary = boolean()?,
        "kk" => settings.normalization = boolean()?,
        "co" if value == "standard" => {}
        "co" | "kn" | "kr" | "kh" | "vt" => {
            return Err(Error::not_implemented(format!(
                "The collation keyword \"{key}\" in \"{tag}\" is not supported"
            )));
        }
        // The others, such as the calendar, do not change the collation.
        _ => {}
    }
    Ok(())
}
