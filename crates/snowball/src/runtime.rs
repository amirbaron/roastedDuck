//! Snowball's runtime (`runtime/utilities.c` of the bundled Snowball), over bytes as in C: a word may
//! hold NUL bytes, and characters are found from the lead bytes alone.
//!
//! As in the C code, a negative result is an error or the end of the text, and a stemmer returns it.

/// A string of a lookup table: its text, how far away the next shorter match is (0 if there is none),
/// the result of the match, and the condition to check (0 if there is none).
#[derive(Debug)]
pub(crate) struct Among(pub &'static str, pub i32, pub i32, pub i32);

/// Checks the condition of `SnowballEnv::among_function`.
type Condition<T> = fn(&mut SnowballEnv, &mut T) -> i32;

#[derive(Debug)]
pub(crate) struct SnowballEnv {
    pub current: Vec<u8>,
    pub cursor: i32,
    pub limit: i32,
    pub limit_backward: i32,
    pub bra: i32,
    pub ket: i32,
    pub among_function: i32,
}

fn is_continuation(byte: u8) -> bool {
    (0x80..0xc0).contains(&byte)
}

impl SnowballEnv {
    pub fn new(value: &[u8]) -> Self {
        Self {
            current: value.to_vec(),
            cursor: 0,
            limit: value.len() as i32,
            limit_backward: 0,
            bra: 0,
            ket: 0,
            among_function: 0,
        }
    }

    pub fn byte(&self, index: i32) -> i32 {
        i32::from(self.current[index as usize])
    }

    pub fn len_utf8(&self) -> i32 {
        self.current
            .iter()
            .filter(|&&byte| !is_continuation(byte))
            .count() as i32
    }

    /// The position `count` characters after the cursor, or -1.
    pub fn skip_utf8(&self, count: i32) -> i32 {
        let mut position = self.cursor;
        for _ in 0..count {
            if position >= self.limit {
                return -1;
            }
            let lead = self.current[position as usize];
            position += 1;
            if lead >= 0xc0 {
                while position < self.limit && is_continuation(self.current[position as usize]) {
                    position += 1;
                }
            }
        }
        position
    }

    /// The position `count` characters before the cursor, or -1.
    pub fn skip_b_utf8(&self, count: i32) -> i32 {
        let mut position = self.cursor;
        for _ in 0..count {
            if position <= self.limit_backward {
                return -1;
            }
            position -= 1;
            if self.current[position as usize] >= 0x80 {
                while position > self.limit_backward && self.current[position as usize] < 0xc0 {
                    position -= 1;
                }
            }
        }
        position
    }

    /// The character at the cursor and its width.
    fn decode_forward(&self) -> Option<(i32, i32)> {
        let rest = self.current.get(self.cursor as usize..self.limit as usize)?;
        let low = |index: usize| i32::from(rest[index] & 0x3f);
        let lead = i32::from(*rest.first()?);
        Some(if lead < 0xc0 || rest.len() == 1 {
            (lead, 1)
        } else if lead < 0xe0 || rest.len() == 2 {
            ((lead & 0x1f) << 6 | low(1), 2)
        } else if lead < 0xf0 || rest.len() == 3 {
            ((lead & 0xf) << 12 | low(1) << 6 | low(2), 3)
        } else {
            ((lead & 0x7) << 18 | low(1) << 12 | low(2) << 6 | low(3), 4)
        })
    }

    /// The character before the cursor and its width.
    fn decode_backward(&self) -> Option<(i32, i32)> {
        let text = self
            .current
            .get(self.limit_backward as usize..self.cursor as usize)?;
        let byte = |back: usize| i32::from(text[text.len() - back]);
        if text.is_empty() {
            return None;
        }
        let last = byte(1);
        if last < 0x80 || text.len() == 1 {
            return Some((last, 1));
        }
        let mut character = last & 0x3f;
        if byte(2) >= 0xc0 || text.len() == 2 {
            return Some(((byte(2) & 0x1f) << 6 | character, 2));
        }
        character |= (byte(2) & 0x3f) << 6;
        if byte(3) >= 0xe0 || text.len() == 3 {
            return Some(((byte(3) & 0xf) << 12 | character, 3));
        }
        Some(((byte(4) & 0x7) << 18 | (byte(3) & 0x3f) << 12 | character, 4))
    }

    /// Moves over one character, or with `repeat` over all, that are in the set (`inside`) or not in it.
    /// Returns -1 at the end of the text, and the width of the first other character.
    fn grouping(
        &mut self,
        set: &[u8],
        min: i32,
        max: i32,
        repeat: bool,
        backward: bool,
        inside: bool,
    ) -> i32 {
        loop {
            let decoded = if backward {
                self.decode_backward()
            } else {
                self.decode_forward()
            };
            let Some((character, width)) = decoded else {
                return -1;
            };
            let member = (min..=max).contains(&character) && {
                let bit = character - min;
                set[(bit >> 3) as usize] & (1 << (bit & 7)) != 0
            };
            if member != inside {
                return width;
            }
            self.cursor += if backward { -width } else { width };
            if !repeat {
                return 0;
            }
        }
    }

    pub fn in_grouping(&mut self, set: &[u8], min: i32, max: i32, repeat: bool) -> i32 {
        self.grouping(set, min, max, repeat, false, true)
    }

    pub fn out_grouping(&mut self, set: &[u8], min: i32, max: i32, repeat: bool) -> i32 {
        self.grouping(set, min, max, repeat, false, false)
    }

    pub fn in_grouping_b(&mut self, set: &[u8], min: i32, max: i32, repeat: bool) -> i32 {
        self.grouping(set, min, max, repeat, true, true)
    }

    pub fn out_grouping_b(&mut self, set: &[u8], min: i32, max: i32, repeat: bool) -> i32 {
        self.grouping(set, min, max, repeat, true, false)
    }

    pub fn eq_s(&mut self, value: impl AsRef<[u8]>) -> bool {
        let value = value.as_ref();
        let found = self.current[self.cursor as usize..self.limit as usize].starts_with(value);
        if found {
            self.cursor += value.len() as i32;
        }
        found
    }

    pub fn eq_s_b(&mut self, value: impl AsRef<[u8]>) -> bool {
        let value = value.as_ref();
        let found = self.cursor - self.limit_backward >= value.len() as i32
            && self.current[..self.cursor as usize].ends_with(value);
        if found {
            self.cursor -= value.len() as i32;
        }
        found
    }

    /// The result of the longest string of the table that the text at the cursor starts with and whose
    /// condition holds, or 0. The strings are sorted.
    pub fn find_among<T>(
        &mut self,
        table: &[Among],
        context: &mut T,
        condition: Option<Condition<T>>,
    ) -> i32 {
        let start = self.cursor;
        let text = &self.current[start as usize..self.limit as usize];
        let (index, common) = search(table, |entry, common| {
            compare(
                entry.0.as_bytes()[common..].iter(),
                text.get(common..).unwrap_or_default().iter(),
            )
        });
        self.first_match(table, index, common, context, condition, |length| start + length)
    }

    /// As `find_among`, for the text before the cursor and strings sorted from their ends.
    pub fn find_among_b<T>(
        &mut self,
        table: &[Among],
        context: &mut T,
        condition: Option<Condition<T>>,
    ) -> i32 {
        let start = self.cursor;
        let text = &self.current[self.limit_backward as usize..start as usize];
        let (index, common) = search(table, |entry, common| {
            compare(
                entry.0.as_bytes()[..entry.0.len() - common].iter().rev(),
                text[..text.len() - common].iter().rev(),
            )
        });
        self.first_match(table, index, common, context, condition, |length| start - length)
    }

    fn first_match<T>(
        &mut self,
        table: &[Among],
        mut index: usize,
        common: usize,
        context: &mut T,
        condition: Option<Condition<T>>,
        end: impl Fn(i32) -> i32,
    ) -> i32 {
        loop {
            let Among(text, shorter, result, function) = &table[index];
            if common >= text.len() {
                self.cursor = end(text.len() as i32);
                let Some(condition) = condition.filter(|_| *function != 0) else {
                    return *result;
                };
                self.among_function = *function;
                if condition(self, context) != 0 {
                    self.cursor = end(text.len() as i32);
                    return *result;
                }
            }
            if *shorter == 0 {
                return 0;
            }
            index = index.wrapping_add_signed(*shorter as isize);
        }
    }

    fn replace(&mut self, bra: i32, ket: i32, value: &[u8]) -> i32 {
        let adjustment = value.len() as i32 - (ket - bra);
        self.current
            .splice(bra as usize..ket as usize, value.iter().copied());
        if adjustment != 0 {
            self.limit += adjustment;
            if self.cursor >= ket {
                self.cursor += adjustment;
            } else if self.cursor > bra {
                self.cursor = bra;
            }
        }
        adjustment
    }

    fn slice_is_valid(&self) -> bool {
        0 <= self.bra
            && self.bra <= self.ket
            && self.ket <= self.limit
            && self.limit <= self.current.len() as i32
    }

    pub fn slice_from_s(&mut self, value: impl AsRef<[u8]>) -> i32 {
        if !self.slice_is_valid() {
            return -1;
        }
        let value = value.as_ref();
        self.replace(self.bra, self.ket, value);
        self.ket = self.bra + value.len() as i32;
        0
    }

    pub fn slice_del(&mut self) -> i32 {
        self.slice_from_s([])
    }

    pub fn slice_to(&self, target: &mut Vec<u8>) -> i32 {
        if !self.slice_is_valid() {
            return -1;
        }
        target.clear();
        target.extend_from_slice(&self.current[self.bra as usize..self.ket as usize]);
        0
    }

    pub fn insert(&mut self, bra: i32, ket: i32, value: impl AsRef<[u8]>) -> i32 {
        let adjustment = self.replace(bra, ket, value.as_ref());
        if bra <= self.ket {
            self.ket += adjustment;
            if bra <= self.bra {
                self.bra += adjustment;
            }
        }
        0
    }
}

/// How many more bytes of the entry the text has, and whether the text sorts before the entry.
fn compare<'a>(entry: impl Iterator<Item = &'a u8>, mut text: impl Iterator<Item = &'a u8>) -> (usize, bool) {
    let mut equal = 0;
    for expected in entry {
        match text.next() {
            Some(byte) if byte == expected => equal += 1,
            Some(byte) => return (equal, byte < expected),
            None => return (equal, true),
        }
    }
    (equal, false)
}

/// The last entry that does not sort after the text, and how many bytes they share.
fn search(table: &[Among], compare: impl Fn(&Among, usize) -> (usize, bool)) -> (usize, usize) {
    let (mut low, mut high) = (0, table.len());
    let (mut common_low, mut common_high) = (0, 0);
    let mut first_inspected = false;
    loop {
        let middle = low + (high - low) / 2;
        let common = common_low.min(common_high);
        let (equal, before) = compare(&table[middle], common);
        if before {
            high = middle;
            common_high = common + equal;
        } else {
            low = middle;
            common_low = common + equal;
        }
        if high - low <= 1 {
            // The search ends without looking at the first entry unless it goes round once more.
            if low > 0 || high == low || first_inspected {
                return (low, common_low);
            }
            first_inspected = true;
        }
    }
}
