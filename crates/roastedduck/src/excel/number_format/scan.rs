//! Splits one section of a format code into symbols and finds out what it formats
//! (`ImpSvNumberformatScan`).

use super::{Result, byte_at};

/// Symbols past this number are ignored.
const MAX_SYMBOLS: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Keyword {
    Exponent,
    AmPm,
    AmPmLetter,
    Month,
    PaddedMonth,
    MonthName,
    FullMonthName,
    MonthLetter,
    Hour,
    PaddedHour,
    Minute,
    PaddedMinute,
    Second,
    PaddedSecond,
    Quarter,
    FullQuarter,
    Day,
    PaddedDay,
    DayName,
    FullDayName,
    /// The name with a comma and a blank.
    LongDayName,
    Week,
    ShortYear,
    Year,
    Era,
    /// Has no text.
    LongEra,
    CurrencyCode,
    General,
}

/// The keywords, in the order in which they are tried.
const KEYWORDS: &[(&[u8], Keyword)] = &[
    (b"GENERAL", Keyword::General),
    (b"RR", Keyword::Year),
    (b"R", Keyword::Year),
    (b"GGG", Keyword::LongEra),
    (b"GG", Keyword::Era),
    (b"G", Keyword::Era),
    (b"EE", Keyword::Year),
    // An exponent if a sign or a digit follows.
    (b"E", Keyword::ShortYear),
    (b"AAAA", Keyword::FullDayName),
    (b"AAA", Keyword::DayName),
    (b"MMMMM", Keyword::MonthLetter),
    (b"WW", Keyword::Week),
    (b"NNNN", Keyword::LongDayName),
    (b"NNN", Keyword::FullDayName),
    (b"CCC", Keyword::CurrencyCode),
    (b"NN", Keyword::DayName),
    (b"YYYY", Keyword::Year),
    (b"YY", Keyword::ShortYear),
    (b"DDDD", Keyword::FullDayName),
    (b"DDD", Keyword::DayName),
    (b"DD", Keyword::PaddedDay),
    (b"D", Keyword::Day),
    (b"QQ", Keyword::FullQuarter),
    (b"Q", Keyword::Quarter),
    (b"SS", Keyword::PaddedSecond),
    (b"S", Keyword::Second),
    (b"HH", Keyword::PaddedHour),
    (b"H", Keyword::Hour),
    (b"MMMM", Keyword::FullMonthName),
    (b"MMM", Keyword::MonthName),
    // Minutes next to hours or seconds.
    (b"MM", Keyword::PaddedMonth),
    (b"M", Keyword::Month),
    (b"A/P", Keyword::AmPmLetter),
    (b"AM/PM", Keyword::AmPm),
];

impl Keyword {
    const fn is_hour(self) -> bool {
        matches!(self, Self::Hour | Self::PaddedHour)
    }

    const fn is_second(self) -> bool {
        matches!(self, Self::Second | Self::PaddedSecond)
    }

    const fn is_time(self) -> bool {
        matches!(
            self,
            Self::AmPm
                | Self::AmPmLetter
                | Self::Hour
                | Self::PaddedHour
                | Self::Minute
                | Self::PaddedMinute
                | Self::Second
                | Self::PaddedSecond
        )
    }

    const fn is_date(self) -> bool {
        !self.is_time() && !matches!(self, Self::Exponent | Self::CurrencyCode | Self::General)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SymbolKind {
    Keyword(Keyword),
    Text,
    /// A character with a meaning that depends on the section; none in a finished one.
    Delimiter,
    /// `_x`: a blank as wide as `x`.
    Blank,
    /// `*x`: `x` as often as it fits, which is never in a string.
    Fill,
    Digits,
    DecimalPoint,
    /// A thousands separator.
    Grouping,
    /// The `E+` of scientific notation.
    Exponent,
    /// The `/` of a fraction.
    Slash,
    /// The blank between a whole number and its fraction.
    FractionBlank,
    Currency,
    /// The brackets and the language of `[$€-407]`.
    CurrencyMarkup,
    /// The separators of dates and times.
    Separator,
    Percent,
    Removed,
}

#[derive(Clone, Debug)]
pub(super) struct Symbol {
    pub(super) kind: SymbolKind,
    pub(super) text: Vec<u8>,
}

impl Symbol {
    fn is(&self, delimiter: u8) -> bool {
        self.kind == SymbolKind::Delimiter && self.text[0] == delimiter
    }

    const fn keyword(&self) -> Option<Keyword> {
        match self.kind {
            SymbolKind::Keyword(keyword) => Some(keyword),
            _ => None,
        }
    }

    const fn is_text(&self) -> bool {
        matches!(self.kind, SymbolKind::Text | SymbolKind::Blank | SymbolKind::Fill)
    }
}

/// What a section formats.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum SectionKind {
    #[default]
    Undefined,
    /// Only text of its own.
    Literal,
    Text,
    Number,
    Percent,
    Currency,
    Scientific,
    Fraction,
    Date,
    Time,
    DateTime,
}

/// The unit that `[h]`, `[m]` or `[s]` counts beyond a day, an hour or a minute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ElapsedUnit {
    Hours,
    Minutes,
    Seconds,
}

/// A section of a format code (`ImpSvNumberformatInfo`).
#[derive(Clone, Debug, Default)]
pub(super) struct Section {
    pub(super) kind: SectionKind,
    pub(super) symbols: Vec<Symbol>,
    /// Whether the thousands are separated.
    pub(super) is_grouped: bool,
    /// How often the number is divided by 1,000: once for each trailing comma.
    pub(super) thousands: usize,
    /// Whether `General` is among the symbols.
    pub(super) has_general: bool,
    pub(super) elapsed: Option<ElapsedUnit>,
    /// The number of digits before the decimal point, after it, and in the exponent or the
    /// denominator.
    pub(super) whole_digits: usize,
    pub(super) decimals: usize,
    pub(super) exponent_digits: usize,
    pub(super) has_am_pm: bool,
    /// The denominator if the code gives it, or 0.
    pub(super) denominator: u32,
}

fn keyword_at(code: &[u8], position: usize) -> Option<(usize, Keyword)> {
    let code = &code[position..];
    KEYWORDS
        .iter()
        .find(|(text, _)| {
            code.get(..text.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(text))
        })
        .map(|(text, keyword)| (text.len(), *keyword))
}

/// The position after the character at `position`.
fn next_character(code: &[u8], position: usize) -> usize {
    let is_continuation = |byte: &&u8| **byte & 0xc0 == 0x80;
    let continuation = code.iter().skip(position + 1).take_while(is_continuation);
    (position + 1 + continuation.count()).min(code.len())
}

fn next_symbol(code: &[u8], position: &mut usize) -> Result<Symbol> {
    let start = *position;
    let mut end = start + 1;
    let kind = match code[start] {
        b'#' | b'0' | b'?' | b'%' | b'@' | b'[' | b']' | b',' | b'.' | b'/' | b'\'' | b' ' | b':' | b'-' => {
            SymbolKind::Delimiter
        }
        b'*' | b'_' | b'\\' => {
            end = next_character(code, end).max(end);
            match code[start] {
                b'*' => SymbolKind::Fill,
                b'_' => SymbolKind::Blank,
                _ => SymbolKind::Text,
            }
        }
        b'"' => {
            let quote = code[end..].iter().position(|&byte| byte == b'"');
            end = quote.map_or(code.len(), |quote| end + quote + 1);
            SymbolKind::Text
        }
        b'1'..=b'9' => SymbolKind::Digits,
        letter if letter.is_ascii_alphabetic() => {
            if let Some((length, mut keyword)) = keyword_at(code, start) {
                end = start + length;
                if length == 1 && letter.eq_ignore_ascii_case(&b'E') {
                    let next = byte_at(code, end)?;
                    if matches!(next, b'+' | b'-' | b'0' | b'#') {
                        keyword = Keyword::Exponent;
                        end += usize::from(matches!(next, b'+' | b'-'));
                    }
                }
                SymbolKind::Keyword(keyword)
            } else {
                while let Some(&next) = code.get(end)
                    && next.is_ascii_alphabetic()
                    && keyword_at(code, end).is_none()
                {
                    end += 1;
                }
                if code.get(end) == Some(&b'/') {
                    byte_at(code, end + 1)?;
                }
                SymbolKind::Text
            }
        }
        _ => SymbolKind::Text,
    };
    *position = end;
    Ok(Symbol {
        kind,
        text: code[start..end].to_vec(),
    })
}

/// Whether a `$` stands outside of quotes, which turns a number into an amount of money.
fn has_currency_symbol(code: &[u8]) -> bool {
    let mut is_quoted = false;
    let mut previous = None;
    for &byte in code {
        match byte {
            b'"' if is_quoted || previous != Some(b'\\') => is_quoted = !is_quoted,
            b'$' if !is_quoted && !matches!(previous, Some(b'"' | b'\\')) => return true,
            _ => {}
        }
        previous = Some(byte);
    }
    false
}

fn strip_quotes(text: &mut Vec<u8>) {
    if text.len() > 1 {
        if text[0] == b'"' && text.last() == Some(&b'"') {
            text.pop();
            text.remove(0);
        } else if text[0] == b'\\' {
            text.remove(0);
        }
    }
}

struct Scanner {
    symbols: Vec<Symbol>,
    has_currency: bool,
    section: Section,
    /// How much of the code was scanned. A mistake is reported by this position, so that one
    /// in the first symbol passes for none.
    position: usize,
    /// The digits since the last point, `/`, `E` or blank before a fraction.
    digits: usize,
    decimal_point: Option<usize>,
    has_subsecond_separator: bool,
}

/// The symbols of a section, or `None` if the code is wrong.
pub(super) fn scan(code: &[u8]) -> Result<Option<Section>> {
    let mut symbols: Vec<Symbol> = Vec::new();
    let mut position = 0;
    let mut has_fill = false;
    while position < code.len() && symbols.len() < MAX_SYMBOLS {
        let symbol = next_symbol(code, &mut position)?;
        if symbol.kind == SymbolKind::Fill {
            if has_fill {
                return Ok(None);
            }
            has_fill = true;
        }
        symbols.push(symbol);
    }
    let mut scanner = Scanner {
        symbols,
        has_currency: has_currency_symbol(code),
        section: Section::default(),
        position: 0,
        digits: 0,
        decimal_point: None,
        has_subsecond_separator: false,
    };
    if !scanner.find_kind() && scanner.position > 0 {
        return Ok(None);
    }
    scanner.position = 0;
    scanner.has_subsecond_separator = false;
    if !scanner.classify()? && scanner.position > 0 {
        return Ok(None);
    }
    let Scanner {
        symbols, mut section, ..
    } = scanner;
    section.symbols = symbols
        .into_iter()
        .filter(|symbol| symbol.kind != SymbolKind::Removed)
        .collect();
    Ok((!section.symbols.is_empty()).then_some(section))
}

impl Scanner {
    fn is(&self, index: usize, byte: u8) -> bool {
        self.symbols
            .get(index)
            .is_some_and(|symbol| symbol.text[0] == byte)
    }

    fn keyword_before(&self, index: usize) -> Option<Keyword> {
        self.symbols[..index].iter().rev().find_map(Symbol::keyword)
    }

    fn keyword_after(&self, index: usize) -> Option<Keyword> {
        self.symbols[index + 1..].iter().find_map(Symbol::keyword)
    }

    /// The last character before a symbol that is neither text nor removed; a blank if there is
    /// none.
    fn character_before(&self, index: usize) -> u8 {
        let is_skipped = |symbol: &&Symbol| symbol.is_text() || symbol.kind == SymbolKind::Removed;
        let mut earlier = self.symbols[..index].iter().rev();
        let symbol = earlier
            .find(|symbol| !is_skipped(symbol))
            .or_else(|| self.symbols[..index].first());
        symbol
            .and_then(|symbol| symbol.text.last().copied())
            .unwrap_or(b' ')
    }

    fn character_after(&self, index: usize) -> u8 {
        let is_skipped = |symbol: &&Symbol| symbol.is_text() || symbol.kind == SymbolKind::Removed;
        let later = &self.symbols[index + 1..];
        let symbol = later
            .iter()
            .find(|symbol| !is_skipped(symbol))
            .or_else(|| later.last());
        symbol.map_or(b' ', |symbol| symbol.text[0])
    }

    /// The zeros after seconds are fractions of them.
    fn is_subsecond_zero(&self, index: usize) -> bool {
        self.keyword_before(index).is_some_and(Keyword::is_second)
            && (self.has_subsecond_separator || index > 0 && self.symbols[index - 1].kind == SymbolKind::Text)
    }

    fn skip_text(&mut self, index: &mut usize) {
        while let Some(symbol) = self.symbols.get(*index)
            && symbol.is_text()
        {
            self.position += symbol.text.len();
            *index += 1;
        }
    }

    /// Finds out what the section formats, and tells minutes from months. Returns false at a
    /// symbol that does not fit.
    fn find_kind(&mut self) -> bool {
        let mut index = 0;
        let mut has_digits = false;
        self.skip_text(&mut index);
        while index < self.symbols.len() {
            let mut is_bracket = false;
            let found = if let Some(keyword) = self.symbols[index].keyword() {
                Some(self.keyword_kind(index, keyword))
            } else {
                match self.symbols[index].text[0] {
                    b'#' | b'?' => {
                        has_digits = true;
                        Some(SectionKind::Number)
                    }
                    b'0' if matches!(self.section.kind, SectionKind::Time | SectionKind::DateTime) => {
                        if !self.is_subsecond_zero(index) {
                            return false;
                        }
                        self.has_subsecond_separator = true;
                        Some(SectionKind::Time)
                    }
                    b'0' => {
                        has_digits = true;
                        Some(SectionKind::Number)
                    }
                    b'%' => Some(SectionKind::Percent),
                    b'/' => Some(SectionKind::Fraction),
                    b'[' => {
                        let next = self.symbols.get(index + 1);
                        let is_text = next.is_some_and(|next| next.kind == SymbolKind::Text);
                        is_bracket = is_text && (self.is(index + 1, b'$') || self.is(index + 1, b'~'));
                        if is_bracket {
                            Some(if self.is(index + 1, b'$') {
                                SectionKind::Currency
                            } else {
                                SectionKind::Date
                            })
                        } else if self.keyword_after(index).is_some_and(|keyword| {
                            keyword.is_hour()
                                || keyword.is_second()
                                || matches!(keyword, Keyword::Month | Keyword::PaddedMonth)
                        }) {
                            Some(SectionKind::Time)
                        } else {
                            return false;
                        }
                    }
                    b'@' => Some(SectionKind::Text),
                    b'.' => {
                        self.has_subsecond_separator = true;
                        None
                    }
                    _ => None,
                }
            };
            if !self.combine_kinds(found) {
                return false;
            }
            self.position += self.symbols[index].text.len();
            index += 1;
            // What a bracket holds is text.
            while is_bracket {
                let Some(symbol) = self.symbols.get_mut(index) else {
                    return false;
                };
                is_bracket = !symbol.is(b']');
                if is_bracket {
                    symbol.kind = SymbolKind::Text;
                }
                self.position += symbol.text.len();
                index += 1;
            }
            self.skip_text(&mut index);
        }
        let has_general = self
            .symbols
            .iter()
            .any(|symbol| symbol.keyword() == Some(Keyword::General));
        let kind = &mut self.section.kind;
        if matches!(kind, SectionKind::Number | SectionKind::Undefined)
            && self.has_currency
            && !has_general
            && has_digits
        {
            *kind = SectionKind::Currency;
        }
        if *kind == SectionKind::Undefined {
            *kind = SectionKind::Literal;
        }
        true
    }

    fn keyword_kind(&mut self, index: usize, keyword: Keyword) -> SectionKind {
        let minute = match keyword {
            Keyword::Month => Some(Keyword::Minute),
            Keyword::PaddedMonth => Some(Keyword::PaddedMinute),
            _ => None,
        };
        if let Some(minute) = minute
            && (self.keyword_before(index).is_some_and(Keyword::is_hour)
                || self.keyword_after(index).is_some_and(Keyword::is_second)
                || self.character_before(index) == b'[')
        {
            self.symbols[index].kind = SymbolKind::Keyword(minute);
            return SectionKind::Time;
        }
        match keyword {
            Keyword::Exponent => SectionKind::Scientific,
            Keyword::CurrencyCode => SectionKind::Currency,
            Keyword::General => SectionKind::Number,
            _ if keyword.is_time() => SectionKind::Time,
            _ => SectionKind::Date,
        }
    }

    /// Combines what the symbols so far format with the next one. Returns false if they do not
    /// go together.
    fn combine_kinds(&mut self, found: Option<SectionKind>) -> bool {
        use SectionKind::{
            Currency, Date, DateTime, Fraction, Number, Percent, Scientific, Text, Time, Undefined,
        };
        let kind = self.section.kind;
        self.section.kind = match (kind, found) {
            (Undefined, found) => found.unwrap_or_default(),
            (Text, _) | (_, Some(Text)) => Text,
            (_, None) => kind,
            (_, Some(found)) if kind == found => kind,
            (Date, Some(Time)) | (Time, Some(Date)) => DateTime,
            (Date | Time, Some(Fraction)) | (DateTime, Some(Date | Time | Fraction)) => kind,
            (Number, Some(found @ (Scientific | Percent | Fraction | Currency))) => found,
            (Date | Time | DateTime | Number, _) if self.has_currency => Undefined,
            (Percent | Scientific | Fraction, Some(Number)) | (Currency, _) => kind,
            _ => return false,
        };
        true
    }

    /// Gives every symbol its final meaning. Returns false at one that does not fit.
    fn classify(&mut self) -> Result<bool> {
        let is_valid = match self.section.kind {
            SectionKind::Undefined => true,
            SectionKind::Literal | SectionKind::Text => {
                for symbol in &mut self.symbols {
                    if !matches!(symbol.kind, SymbolKind::Blank | SymbolKind::Fill)
                        && symbol.kind != SymbolKind::Keyword(Keyword::General)
                        && !symbol.is(b'@')
                    {
                        symbol.kind = SymbolKind::Text;
                    }
                }
                true
            }
            SectionKind::Date => {
                self.classify_date();
                true
            }
            SectionKind::Time => self.classify_time(),
            SectionKind::DateTime => self.classify_date_time(),
            _ => self.classify_number()?,
        };
        if !is_valid {
            return Ok(false);
        }
        let section = &self.section;
        let is_complete = match section.kind {
            SectionKind::Scientific => {
                section.whole_digits + section.decimals > 0 && section.exponent_digits > 0
            }
            SectionKind::Fraction => (1..=8).contains(&section.exponent_digits),
            _ => true,
        };
        if is_complete {
            self.join_text();
        }
        Ok(is_complete)
    }

    /// Passes a symbol, giving it a meaning.
    fn pass(&mut self, index: &mut usize, kind: SymbolKind) {
        self.symbols[*index].kind = kind;
        self.position += self.symbols[*index].text.len();
        *index += 1;
    }

    /// Passes the symbols that are `byte` and appends them to the one at `target`.
    fn absorb(&mut self, index: &mut usize, target: usize, byte: u8) {
        while self.is(*index, byte) {
            self.symbols[target].text.push(byte);
            self.pass(index, SymbolKind::Removed);
        }
    }

    fn classify_number(&mut self) -> Result<bool> {
        let kind = self.section.kind;
        let is_fraction = kind == SectionKind::Fraction;
        let mut exponent = None;
        let mut blank = None;
        let mut slash = false;
        let mut index = 0;
        while index < self.symbols.len() {
            match self.symbols[index].kind {
                SymbolKind::Keyword(Keyword::General) => {
                    self.section.has_general = true;
                    self.position += self.symbols[index].text.len();
                    index += 1;
                }
                SymbolKind::Blank | SymbolKind::Fill | SymbolKind::Keyword(Keyword::CurrencyCode) => {
                    self.position += self.symbols[index].text.len();
                    index += 1;
                }
                SymbolKind::Keyword(Keyword::Exponent) if kind == SectionKind::Scientific => {
                    if exponent.is_some() {
                        return Ok(false);
                    }
                    exponent = Some(index);
                    let digits = std::mem::take(&mut self.digits);
                    if self.decimal_point.is_some() {
                        self.section.decimals = digits;
                    } else {
                        self.section.whole_digits = digits;
                    }
                    self.pass(&mut index, SymbolKind::Exponent);
                }
                SymbolKind::Text | SymbolKind::Keyword(_) => {
                    if is_fraction && self.is(index, b' ') {
                        if blank.is_none() && !slash {
                            if self.decimal_point.is_some() && self.digits > 0 {
                                return Ok(false);
                            }
                            blank = Some(index);
                            self.section.whole_digits = std::mem::take(&mut self.digits);
                        }
                        self.pass(&mut index, SymbolKind::FractionBlank);
                    } else {
                        self.pass(&mut index, SymbolKind::Text);
                    }
                }
                SymbolKind::Delimiter => match self.symbols[index].text[0] {
                    b'#' | b'0' | b'?' => {
                        if self.section.thousands > 0 || self.section.has_general {
                            return Ok(false);
                        }
                        while self.is(index, b'#') || self.is(index, b'0') || self.is(index, b'?') {
                            self.digits += 1;
                            self.pass(&mut index, SymbolKind::Digits);
                        }
                    }
                    // `0.--`
                    b'-' if index > 0 && self.decimal_point == Some(index - 1) => {
                        let first = index;
                        self.digits += 1;
                        self.pass(&mut index, SymbolKind::Digits);
                        while self.is(index, b'-') {
                            // The last of three or more dashes of a currency is a minus sign.
                            if kind == SectionKind::Currency
                                && self.symbols[first].text.len() >= 2
                                && !self.is(index + 1, b'-')
                            {
                                break;
                            }
                            self.symbols[first].text.push(b'-');
                            self.digits += 1;
                            self.pass(&mut index, SymbolKind::Removed);
                        }
                    }
                    b',' => {
                        let follows_digit = index > 0 && matches!(self.character_before(index), b'#' | b'0');
                        let previous = self.symbols[..index]
                            .iter()
                            .rev()
                            .find(|symbol| symbol.kind != SymbolKind::Removed)
                            .or_else(|| self.symbols[..index].first());
                        if exponent.is_some() || blank.is_some() || slash {
                            self.pass(&mut index, SymbolKind::Removed);
                        } else if follows_digit
                            && index + 1 < self.symbols.len()
                            && matches!(self.character_after(index), b'#' | b'0')
                        {
                            // The separators are put where they belong below.
                            self.section.is_grouped = true;
                            self.pass(&mut index, SymbolKind::Removed);
                        } else if follows_digit
                            && previous.is_some_and(|previous| previous.kind == SymbolKind::Digits)
                            && !self.section.has_general
                        {
                            while self.is(index, b',') {
                                self.section.thousands += 1;
                                self.pass(&mut index, SymbolKind::Grouping);
                            }
                        } else {
                            let first = index;
                            self.pass(&mut index, SymbolKind::Text);
                            self.absorb(&mut index, first, b',');
                        }
                    }
                    b'.' => {
                        if blank.is_some() || slash {
                            return Ok(false);
                        }
                        if exponent.is_some() {
                            self.pass(&mut index, SymbolKind::Removed);
                        } else if self.decimal_point.is_some() {
                            let first = index;
                            self.pass(&mut index, SymbolKind::Text);
                            self.absorb(&mut index, first, b'.');
                        } else {
                            self.decimal_point = Some(index);
                            self.section.whole_digits = std::mem::take(&mut self.digits);
                            self.pass(&mut index, SymbolKind::DecimalPoint);
                        }
                    }
                    // Seen again as text, where it is the blank before the fraction.
                    b' ' if is_fraction => {
                        if blank.is_none() && !slash {
                            if self.decimal_point.is_some() && self.digits > 0 {
                                return Ok(false);
                            }
                            blank = Some(index);
                            self.section.whole_digits = std::mem::take(&mut self.digits);
                        }
                        self.symbols[index].kind = SymbolKind::Text;
                        self.position += 1;
                    }
                    separator @ (b'\'' | b' ') => {
                        let first = index;
                        self.pass(&mut index, SymbolKind::Text);
                        self.absorb(&mut index, first, separator);
                    }
                    b'/' if is_fraction => {
                        if index == 0
                            || !matches!(
                                self.symbols[index - 1].kind,
                                SymbolKind::Digits | SymbolKind::Removed
                            )
                        {
                            self.position = self.position.max(1);
                            return Ok(false);
                        }
                        if slash && !(self.decimal_point.is_some() && self.digits > 0) {
                            return Ok(false);
                        }
                        slash = true;
                        self.section.decimals = std::mem::take(&mut self.digits);
                        self.pass(&mut index, SymbolKind::Slash);
                    }
                    b'[' if kind == SectionKind::Currency
                        && self.is(index + 1, b'$')
                        && self.symbols[index + 1].kind == SymbolKind::Text =>
                    {
                        if !self.classify_currency(&mut index) {
                            return Ok(false);
                        }
                    }
                    b'%' if kind == SectionKind::Percent => self.pass(&mut index, SymbolKind::Percent),
                    _ => self.pass(&mut index, SymbolKind::Text),
                },
                SymbolKind::Digits if is_fraction => {
                    let mut denominator = Vec::new();
                    while let Some(symbol) = self.symbols.get(index)
                        && (denominator.is_empty()
                            || symbol.kind == SymbolKind::Digits
                            || symbol.text[0] == b'0')
                    {
                        denominator.extend_from_slice(&symbol.text);
                        self.digits += 1;
                        self.pass(&mut index, SymbolKind::Digits);
                    }
                    let number = std::str::from_utf8(&denominator)
                        .ok()
                        .and_then(|digits| digits.parse::<i32>().ok());
                    self.section.denominator = number.ok_or(super::Unformattable)?.unsigned_abs();
                }
                _ => {
                    self.position += self.symbols[index].text.len();
                    index += 1;
                }
            }
        }
        let digits = self.digits;
        let section = &mut self.section;
        let (is_exponent, is_decimal) = if is_fraction {
            (slash, blank.is_some())
        } else {
            (exponent.is_some(), self.decimal_point.is_some())
        };
        if is_exponent {
            section.exponent_digits = digits;
        } else if is_decimal {
            section.decimals = digits;
        } else {
            section.whole_digits = digits;
        }
        if section.is_grouped {
            let end = if slash {
                blank.unwrap_or(0)
            } else {
                self.decimal_point.or(exponent).unwrap_or(self.symbols.len())
            };
            if !self.separate_groups(end) {
                return Ok(false);
            }
        }
        self.join_digits();
        Ok(true)
    }

    /// `[$€-407]`, from the opening bracket. The symbol is one symbol and the language another.
    fn classify_currency(&mut self, index: &mut usize) -> bool {
        self.pass(index, SymbolKind::CurrencyMarkup);
        self.pass(index, SymbolKind::Removed);
        if *index >= self.symbols.len() {
            return false;
        }
        let mut target = *index;
        let mut has_language = false;
        self.pass(index, SymbolKind::Currency);
        while *index < self.symbols.len() && !self.is(*index, b']') {
            if !has_language && self.is(*index, b'-') {
                has_language = true;
                target = *index;
                self.pass(index, SymbolKind::CurrencyMarkup);
            } else {
                let text = self.symbols[*index].text.clone();
                self.symbols[target].text.extend_from_slice(&text);
                self.pass(index, SymbolKind::Removed);
            }
        }
        let is_closed = *index < self.symbols.len();
        if is_closed {
            self.pass(index, SymbolKind::CurrencyMarkup);
        }
        is_closed
    }

    /// Puts a separator before every third digit left of `end`.
    fn separate_groups(&mut self, end: usize) -> bool {
        let mut digits = 0;
        let mut group_end = 3;
        let mut first_digit = end;
        let mut first_separator = end;
        let mut index = end;
        while index > 0 {
            index -= 1;
            if self.symbols[index].kind != SymbolKind::Digits {
                continue;
            }
            first_digit = index;
            digits += self.symbols[index].text.len();
            if index == 0 || digits < group_end {
                continue;
            }
            let separator = Symbol {
                kind: SymbolKind::Grouping,
                text: b",".to_vec(),
            };
            if self.symbols.len() >= MAX_SYMBOLS {
                return false;
            }
            if self.symbols[index - 1].kind == SymbolKind::Removed {
                index -= 1;
                self.symbols[index] = separator;
            } else if self.symbols.len() + 1 >= MAX_SYMBOLS {
                return false;
            } else {
                self.symbols.insert(index, separator);
            }
            first_digit = index + 1;
            first_separator = index;
            group_end += 3;
        }
        // There is no digit left of the first separator.
        if first_separator < first_digit {
            self.symbols[first_separator].kind = SymbolKind::Removed;
        }
        true
    }

    fn join_digits(&mut self) {
        let mut first = None;
        for index in 0..self.symbols.len() {
            if self.symbols[index].kind != SymbolKind::Digits {
                first = None;
            } else if let Some(first) = first {
                let text = std::mem::take(&mut self.symbols[index].text);
                self.symbols[index].kind = SymbolKind::Removed;
                let first: &mut Symbol = &mut self.symbols[first];
                first.text.extend_from_slice(&text);
            } else {
                first = Some(index);
            }
        }
    }

    fn classify_date(&mut self) {
        for symbol in &mut self.symbols {
            symbol.kind = match symbol.kind {
                SymbolKind::Delimiter if symbol.text == b"/" => SymbolKind::Separator,
                SymbolKind::Keyword(keyword) if keyword.is_date() => symbol.kind,
                SymbolKind::Blank | SymbolKind::Fill => symbol.kind,
                _ => SymbolKind::Text,
            };
        }
    }

    /// The zeros after the seconds.
    fn classify_subseconds(&mut self, index: &mut usize) {
        self.has_subsecond_separator = true;
        let first = *index;
        self.digits += 1;
        self.pass(index, SymbolKind::Digits);
        while self.is(*index, b'0') {
            self.symbols[first].text.push(b'0');
            self.digits += 1;
            self.pass(index, SymbolKind::Removed);
        }
    }

    /// The separators of times.
    fn classify_time_separator(&mut self, index: &mut usize) {
        self.has_subsecond_separator |= self.is(*index, b'.');
        let is_separator = self.is(*index, b'.') || self.is(*index, b':');
        let kind = if is_separator {
            SymbolKind::Separator
        } else {
            SymbolKind::Text
        };
        self.pass(index, kind);
    }

    fn classify_time(&mut self) -> bool {
        let mut is_elapsed = false;
        let mut index = 0;
        while index < self.symbols.len() {
            let kind = self.symbols[index].kind;
            match kind {
                SymbolKind::Delimiter => match self.symbols[index].text[0] {
                    b'0' if self.is_subsecond_zero(index) => self.classify_subseconds(&mut index),
                    b'0' | b'#' | b'?' => return false,
                    b'[' if !is_elapsed => {
                        is_elapsed = true;
                        self.section.elapsed = match self.character_after(index).to_ascii_uppercase() {
                            b'H' => Some(ElapsedUnit::Hours),
                            b'M' => Some(ElapsedUnit::Minutes),
                            b'S' => Some(ElapsedUnit::Seconds),
                            _ => return false,
                        };
                        self.pass(&mut index, kind);
                    }
                    b']' if is_elapsed => self.pass(&mut index, kind),
                    b'[' | b']' => return false,
                    _ => self.classify_time_separator(&mut index),
                },
                SymbolKind::Keyword(keyword) if keyword.is_time() => {
                    self.section.has_am_pm |= matches!(keyword, Keyword::AmPm | Keyword::AmPmLetter);
                    self.pass(&mut index, kind);
                }
                SymbolKind::Blank | SymbolKind::Fill => self.pass(&mut index, kind),
                _ => self.pass(&mut index, SymbolKind::Text),
            }
        }
        self.section.decimals = self.digits;
        true
    }

    fn classify_date_time(&mut self) -> bool {
        let mut is_time = false;
        let mut index = 0;
        while index < self.symbols.len() {
            let kind = self.symbols[index].kind;
            match kind {
                SymbolKind::Delimiter => match self.symbols[index].text[0] {
                    b'0' if is_time && self.is_subsecond_zero(index) => self.classify_subseconds(&mut index),
                    b'0' | b'#' | b'?' => return false,
                    _ if is_time => self.classify_time_separator(&mut index),
                    b'/' => self.pass(&mut index, SymbolKind::Separator),
                    _ => self.pass(&mut index, SymbolKind::Text),
                },
                SymbolKind::Keyword(keyword) if keyword.is_time() || keyword.is_date() => {
                    is_time = keyword.is_time();
                    self.section.has_am_pm |= matches!(keyword, Keyword::AmPm | Keyword::AmPmLetter);
                    self.pass(&mut index, kind);
                }
                SymbolKind::Blank | SymbolKind::Fill => self.pass(&mut index, kind),
                _ => self.pass(&mut index, SymbolKind::Text),
            }
        }
        self.section.decimals = self.digits;
        true
    }

    /// Removes the quotes, and joins text that follows other text.
    fn join_text(&mut self) {
        let mut first = None;
        for index in 0..self.symbols.len() {
            match self.symbols[index].kind {
                SymbolKind::Text => {
                    strip_quotes(&mut self.symbols[index].text);
                    if let Some(first) = first {
                        let text = std::mem::take(&mut self.symbols[index].text);
                        self.symbols[index].kind = SymbolKind::Removed;
                        let first: &mut Symbol = &mut self.symbols[first];
                        first.text.extend_from_slice(&text);
                    } else {
                        first = Some(index);
                    }
                }
                SymbolKind::Currency => {
                    strip_quotes(&mut self.symbols[index].text);
                    first = None;
                }
                _ => first = None,
            }
        }
    }
}
