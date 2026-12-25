//! Formats numbers by a scanned section (`SvNumberformat::GetOutputString`).

use super::date::Date;
use super::decimal::{Notation, decimal_text, round};
use super::scan::{ElapsedUnit, Keyword, Section, SectionKind, Symbol, SymbolKind};
use super::{Result, Unformattable};

/// What replaces a number that is too large for its format.
const TOO_LARGE: &[u8] = b"###";
const MAX_COUNT: f64 = u32::MAX as f64;
const SECONDS_PER_DAY: f64 = 86_400.0;
/// The days from 1899-12-30 to 1970.
const UNIX_EPOCH: f64 = 25_569.0;
/// Larger numbers without a format are in scientific notation.
const MAX_STANDARD: f64 = 1e15;
const STANDARD_DECIMALS: i32 = 2;

/// A number as `General` shows it.
pub(super) fn standard(number: f64) -> Vec<u8> {
    let mut text = standard_magnitude(number.abs());
    if number < 0.0 && text != b"0" {
        text.insert(0, b'-');
    }
    text
}

fn standard_magnitude(number: f64) -> Vec<u8> {
    if number > MAX_STANDARD {
        decimal_text(number, Notation::Scientific, STANDARD_DECIMALS, false)
    } else {
        decimal_text(number, Notation::Fixed, STANDARD_DECIMALS, true)
    }
}

/// `has_sign` tells whether negative numbers get a minus sign, which only the first section
/// writes.
pub(super) fn render(section: &Section, number: f64, has_sign: bool) -> Result<Vec<u8>> {
    let has_sign = has_sign && number < 0.0;
    match section.kind {
        SectionKind::Undefined => Ok(Vec::new()),
        SectionKind::Literal | SectionKind::Text => Ok(literal(section)),
        SectionKind::Date => {
            let date = Date::from_serial((number - UNIX_EPOCH) + UNIX_EPOCH);
            date_time(section, Some(date), &Clock::default())
        }
        SectionKind::Time => time(section, number, has_sign),
        SectionKind::DateTime => {
            let mut days = number - UNIX_EPOCH;
            let mut seconds = round((days - days.floor()) * SECONDS_PER_DAY, section.decimals);
            if seconds >= SECONDS_PER_DAY {
                seconds -= SECONDS_PER_DAY;
                days = (days + 0.5).floor() + seconds;
            }
            let date = Date::from_serial(days + UNIX_EPOCH);
            date_time(section, Some(date), &Clock::new(section, seconds))
        }
        SectionKind::Number | SectionKind::Percent | SectionKind::Currency => {
            decimal(section, number.abs(), has_sign)
        }
        SectionKind::Scientific => scientific(section, number.abs(), has_sign),
        SectionKind::Fraction => Ok(fraction(section, number.abs(), has_sign)),
    }
}

fn literal(section: &Section) -> Vec<u8> {
    let mut text = Vec::new();
    for symbol in &section.symbols {
        match symbol.kind {
            SymbolKind::Blank => text.push(b' '),
            SymbolKind::Text => text.extend_from_slice(&symbol.text),
            _ => {}
        }
    }
    text
}

/// A time of day, or the units of a duration.
#[derive(Default)]
struct Clock {
    hours: u64,
    minutes: u64,
    seconds: u64,
    /// The decimals of the seconds.
    subseconds: Vec<u8>,
    is_afternoon: bool,
}

impl Clock {
    fn new(section: &Section, seconds: f64) -> Self {
        let whole = seconds.floor() as u64;
        let fraction = decimal_text(
            seconds - whole as f64,
            Notation::Fixed,
            section.decimals as i32,
            false,
        );
        let fraction = trim_start(&fraction, b'0');
        let (mut hours, minutes, seconds) = match section.elapsed {
            None => (whole / 3600 % 24, whole % 3600 / 60, whole % 60),
            Some(ElapsedUnit::Hours) => (whole / 3600, whole % 3600 / 60, whole % 60),
            Some(ElapsedUnit::Minutes) => (0, whole / 60, whole % 60),
            Some(ElapsedUnit::Seconds) => (0, 0, whole),
        };
        // `A/P` in a wrong section counts as the afternoon.
        let is_afternoon = hours >= 12 || !section.has_am_pm;
        if section.has_am_pm {
            hours = match hours {
                0 => 12,
                13.. => hours - 12,
                _ => hours,
            };
        }
        Self {
            hours,
            minutes,
            seconds,
            subseconds: trim_start(fraction, b'.').to_vec(),
            is_afternoon,
        }
    }
}

fn trim_start(text: &[u8], byte: u8) -> &[u8] {
    let count = text.iter().take_while(|&&other| other == byte).count();
    &text[count..]
}

fn time(section: &Section, number: f64, mut is_negative: bool) -> Result<Vec<u8>> {
    let is_elapsed = section.elapsed.is_some();
    let mut days = number.abs();
    if is_elapsed {
        if days > 1e10 {
            return Ok(TOO_LARGE.to_vec());
        }
    } else {
        days -= days.floor();
        if is_negative {
            days = 1.0 - days;
        }
    }
    let seconds = round(days * SECONDS_PER_DAY, section.decimals);
    if seconds.floor() > MAX_COUNT {
        return Ok(TOO_LARGE.to_vec());
    }
    is_negative &= seconds != 0.0;
    let mut text = date_time(section, None, &Clock::new(section, seconds))?;
    if is_negative && is_elapsed {
        text.insert(0, b'-');
    }
    Ok(text)
}

fn date_time(section: &Section, date: Option<Date>, clock: &Clock) -> Result<Vec<u8>> {
    let mut text = Vec::new();
    let mut subseconds = clock.subseconds.iter();
    let mut subsecond_digits = section.decimals;
    for symbol in &section.symbols {
        match symbol.kind {
            SymbolKind::Blank => text.push(b' '),
            SymbolKind::Text | SymbolKind::Separator => text.extend_from_slice(&symbol.text),
            SymbolKind::Digits => {
                let count = symbol.text.len().min(subsecond_digits);
                subsecond_digits -= count;
                for _ in 0..count {
                    text.push(*subseconds.next().ok_or(Unformattable)?);
                }
            }
            SymbolKind::Keyword(keyword) => {
                if !push_time(&mut text, keyword, clock)
                    && let Some(date) = date
                {
                    push_date(&mut text, keyword, date);
                }
            }
            _ => {}
        }
    }
    Ok(text)
}

fn push_number(text: &mut Vec<u8>, number: u64, width: usize) {
    text.extend_from_slice(format!("{number:0width$}").as_bytes());
}

/// Returns whether the keyword is one of times.
fn push_time(text: &mut Vec<u8>, keyword: Keyword, clock: &Clock) -> bool {
    match keyword {
        Keyword::AmPm => text.extend_from_slice(if clock.is_afternoon { b"PM" } else { b"AM" }),
        Keyword::AmPmLetter => text.push(if clock.is_afternoon { b'p' } else { b'a' }),
        Keyword::Hour => push_number(text, clock.hours, 1),
        Keyword::PaddedHour => push_number(text, clock.hours, 2),
        Keyword::Minute => push_number(text, clock.minutes, 1),
        Keyword::PaddedMinute => push_number(text, clock.minutes, 2),
        Keyword::Second => push_number(text, clock.seconds, 1),
        Keyword::PaddedSecond => push_number(text, clock.seconds, 2),
        _ => return false,
    }
    true
}

fn push_date(text: &mut Vec<u8>, keyword: Keyword, date: Date) {
    let year = date.year.unsigned_abs();
    let day = date.day.unsigned_abs();
    let month = date.month as u64;
    match keyword {
        Keyword::Month => push_number(text, month, 1),
        Keyword::PaddedMonth => push_number(text, month, 2),
        Keyword::MonthName => text.extend_from_slice(&date.month_name().as_bytes()[..3]),
        Keyword::FullMonthName => text.extend_from_slice(date.month_name().as_bytes()),
        Keyword::MonthLetter => text.push(date.month_name().as_bytes()[0]),
        Keyword::Quarter => text.extend_from_slice(format!("Q{}", date.quarter()).as_bytes()),
        Keyword::FullQuarter => {
            let quarter = ["1st", "2nd", "3rd", "4th"][date.quarter() - 1];
            text.extend_from_slice(format!("{quarter} quarter").as_bytes());
        }
        Keyword::Day => push_number(text, day, 1),
        Keyword::PaddedDay => push_number(text, day, 2),
        Keyword::DayName => text.extend_from_slice(&date.weekday_name().as_bytes()[..3]),
        Keyword::FullDayName => text.extend_from_slice(date.weekday_name().as_bytes()),
        Keyword::LongDayName => {
            text.extend_from_slice(date.weekday_name().as_bytes());
            text.extend_from_slice(b", ");
        }
        Keyword::Week => push_number(text, date.week().unsigned_abs(), 1),
        Keyword::ShortYear if year < 100 => push_number(text, year, 1),
        Keyword::ShortYear => push_number(text, year % 100, 2),
        Keyword::Year => push_number(text, year, 1),
        // The only era of the language.
        Keyword::Era => text.extend_from_slice(b"BC"),
        _ => {}
    }
}

fn insert(text: &mut Vec<u8>, position: usize, bytes: &[u8]) {
    text.splice(position..position, bytes.iter().copied());
}

/// The power of ten above a positive number (`GetPrecExp`).
fn digits_before_point(number: f64) -> i32 {
    if !(1e-7..=1e7).contains(&number) {
        return (number.log10().floor() as i32).saturating_add(1);
    }
    let mut number = number;
    let mut digits = 1;
    while number < 1.0 {
        number *= 10.0;
        digits -= 1;
    }
    while number >= 10.0 {
        number /= 10.0;
        digits += 1;
    }
    digits
}

/// The most digits of a number that mean something.
const PRECISION: i32 = 15;

/// The digits of a number without leading zeros (a zero before the point stays if there are no
/// decimals) and without a point, and whether its decimals
/// are all zeros.
fn digits(number: f64, decimals: usize) -> (Vec<u8>, bool) {
    if decimals == 0 && number == 0.0 {
        return (Vec::new(), false);
    }
    let before_point = if number > 0.0 {
        digits_before_point(number)
    } else {
        0
    };
    let precise = PRECISION - before_point;
    let mut text = if before_point < PRECISION && decimals as i32 > precise {
        let mut text = decimal_text(number, Notation::Fixed, precise, false);
        text.extend(std::iter::repeat_n(b'0', (decimals as i32 - precise) as usize));
        text
    } else {
        decimal_text(number, Notation::Fixed, decimals as i32, false)
    };
    let zeros = text.iter().take_while(|&&byte| byte == b'0').count();
    text.drain(..zeros.min(text.len() - 1));
    let mut is_whole = false;
    if let Some(point) = text.iter().position(|&byte| byte == b'.') {
        is_whole = text[point + 1..].iter().all(|&byte| byte == b'0');
        text.remove(point);
    }
    (text, is_whole)
}

fn decimal(section: &Section, mut number: f64, mut is_negative: bool) -> Result<Vec<u8>> {
    if section.kind == SectionKind::Percent {
        if number.is_nan() || number >= 1.7e306 {
            return Ok(TOO_LARGE.to_vec());
        }
        number *= 100.0;
    }
    let mut text = Vec::new();
    let mut is_whole = false;
    if !section.has_general {
        for _ in 0..section.thousands {
            number = if number > 2.3e-305 { number / 1000.0 } else { 0.0 };
        }
        (text, is_whole) = digits(number, section.decimals);
        is_negative &= !text.is_empty();
    }
    let mut filler = Filler::new(section, number, text);
    if section.decimals > 0 {
        filler.fill_decimals(is_whole)?;
    }
    filler.fill_whole(section.whole_digits);
    let mut text = filler.text;
    if section.decimals > 0 && text.len() > 1 && text.last() == Some(&b'.') {
        text.pop();
    }
    if is_negative {
        text.insert(0, b'-');
    }
    Ok(text)
}

fn scientific(section: &Section, number: f64, is_negative: bool) -> Result<Vec<u8>> {
    let digits = section.whole_digits + section.decimals;
    let mut mantissa = decimal_text(number, Notation::Scientific, digits as i32 - 1, false);
    let mut exponent_text = Vec::new();
    let mut is_small = false;
    if let Some(position) = mantissa.iter().position(|&byte| byte == b'E') {
        let exponent = std::str::from_utf8(&mantissa[position + 1..])
            .ok()
            .and_then(|exponent| exponent.parse::<i32>().ok())
            .ok_or(Unformattable)?;
        is_small = mantissa[position + 1] == b'-';
        exponent_text = mantissa[position + 2..].to_vec();
        mantissa.truncate(position);
        mantissa.retain(|&byte| byte != b'.');
        if section.whole_digits != 1 {
            let exponent = exponent - (section.whole_digits as i32 - 1);
            is_small = exponent < 0;
            exponent_text = exponent.unsigned_abs().to_string().into_bytes();
        }
    }

    let mut filler = Filler::new(section, number, exponent_text);
    filler.fill_until(SymbolKind::Exponent);
    let zeros = filler.text[..filler.position]
        .iter()
        .take_while(|&&byte| byte == b'0')
        .count();
    filler.text.drain(..zeros);
    let symbol = &section.symbols[filler.symbol];
    let mut has_mantissa = true;
    if symbol.kind == SymbolKind::Exponent {
        if is_small {
            filler.text.insert(0, b'-');
        } else if symbol.text.get(1) == Some(&b'+') {
            filler.text.insert(0, b'+');
        }
        filler.text.insert(0, symbol.text[0]);
        has_mantissa = filler.step();
    }
    let exponent = std::mem::take(&mut filler.text);
    if has_mantissa {
        filler.position = mantissa.len();
        filler.text = mantissa;
        filler.fill_whole(digits);
    }
    let mut text = filler.text;
    if is_negative {
        text.insert(0, b'-');
    }
    text.extend_from_slice(&exponent);
    Ok(text)
}

fn fraction(section: &Section, number: f64, is_negative: bool) -> Vec<u8> {
    let mut whole = number.floor();
    if whole > MAX_COUNT {
        return TOO_LARGE.to_vec();
    }
    let mut rest = number - whole;
    let (mut numerator, mut denominator) = if section.denominator > 0 {
        let denominator = u64::from(section.denominator);
        let scaled = rest * denominator as f64;
        let numerator = scaled.floor() as u64 + u64::from(scaled - scaled.floor() >= 0.5);
        (numerator, denominator)
    } else if section.exponent_digits <= 3 {
        closest_fraction(&mut rest, 10_u64.pow(section.exponent_digits as u32) - 1)
    } else {
        long_fraction(rest, section.exponent_digits as u32)
    };
    let is_long = section.denominator == 0 && section.exponent_digits > 3;
    if numerator == denominator && !is_long {
        whole += 1.0;
        numerator = 0;
        denominator = 1;
    }

    let has_whole = section.whole_digits > 0;
    let mut whole_text = Vec::new();
    if !has_whole {
        let total = whole * denominator as f64 + numerator as f64;
        if total > MAX_COUNT {
            return TOO_LARGE.to_vec();
        }
        numerator = total.floor() as u64;
    } else if whole != 0.0 || numerator == 0 {
        whole_text = format!("{whole:.0}").into_bytes();
    }
    let is_hidden = has_whole && numerator == 0;
    let count_text = |count: u64| {
        if is_hidden {
            Vec::new()
        } else {
            count.to_string().into_bytes()
        }
    };

    let mut filler = Filler::new(section, rest, count_text(denominator));
    filler.fill_until(SymbolKind::Slash);
    let mut goes_on = true;
    let symbol = &section.symbols[filler.symbol];
    if symbol.kind == SymbolKind::Slash {
        filler
            .text
            .insert(0, if is_hidden { b' ' } else { symbol.text[0] });
        goes_on = filler.step();
    }
    let denominator_text = std::mem::take(&mut filler.text);
    if goes_on {
        filler.text = count_text(numerator);
        filler.fill_until(SymbolKind::FractionBlank);
        let symbol = &section.symbols[filler.symbol];
        if symbol.kind == SymbolKind::FractionBlank {
            insert(&mut filler.text, 0, &symbol.text);
            goes_on = filler.step();
        }
    }
    let numerator_text = std::mem::take(&mut filler.text);
    if goes_on && !whole_text.is_empty() {
        filler.position = whole_text.len();
        filler.text = whole_text;
        filler.fill_whole(section.whole_digits);
    }
    let mut text = Vec::new();
    if is_negative && (numerator != 0 || whole != 0.0) {
        text.push(b'-');
    }
    text.extend_from_slice(&filler.text);
    text.extend_from_slice(&numerator_text);
    text.extend_from_slice(&denominator_text);
    text
}

const fn greatest_common_divisor(mut left: u64, mut right: u64) -> u64 {
    while right != 0 {
        (left, right) = (right, left % right);
    }
    left
}

/// Like [`greatest_common_divisor`], but a small remainder counts as none (`ImpGGTRound`).
fn rounded_common_divisor(mut left: u64, mut right: u64) -> u64 {
    if right == 0 {
        return left;
    }
    let mut rest = left % right;
    while rest as f64 / right as f64 > 1e-2 {
        (left, right) = (right, rest);
        rest = left % right;
    }
    right
}

/// The closest fraction to a number below 1 with a denominator up to `limit`, found by walking
/// through the Farey sequence. Numbers above a half are mirrored, also for the caller.
fn closest_fraction(number: &mut f64, limit: u64) -> (u64, u64) {
    let is_upper_half = *number > 0.5;
    if is_upper_half {
        *number -= (*number - 0.5) * 2.0;
    }
    let ratio = |numerator: u64, denominator: u64| numerator as f64 / denominator as f64;
    // Neighbors in the sequence around the number.
    let mut low = ((*number * limit as f64).floor() as u64, limit);
    let mut high = (1, limit);
    if low.0 == 0 {
        low.1 = 1;
    } else if low.0 == (limit - 1) / 2 {
        high.1 = 2;
    } else if low.0 == 1 {
        high.1 = limit - 1;
    } else {
        high = (low.0, limit - 1);
        let lower_bound = ratio(low.0, low.1);
        let mut upper_bound = ratio(high.0, high.1);
        let divisor = greatest_common_divisor(low.1, low.0);
        low = (low.0 / divisor, low.1 / divisor);
        let (mut numerator, mut denominator) = high;
        loop {
            loop {
                while ratio(numerator, denominator) > upper_bound {
                    numerator -= 1;
                }
                while ratio(numerator, denominator) < lower_bound && denominator > 1 {
                    denominator -= 1;
                }
                let value = ratio(numerator, denominator);
                if value <= upper_bound {
                    upper_bound = value;
                    break;
                }
                if denominator == 1 {
                    break;
                }
            }
            let divisor = greatest_common_divisor(denominator, numerator);
            high = (numerator / divisor, denominator / divisor);
            if high.0 * low.1 == low.0 * high.1 + 1 || denominator <= 1 {
                break;
            }
            denominator -= 1;
        }
    }
    while *number > ratio(high.0, high.1) {
        let factor = (low.1 + limit) / high.1;
        (low, high) = (high, (factor * high.0 - low.0, factor * high.1 - low.1));
    }
    let is_low = *number - ratio(low.0, low.1) < ratio(high.0, high.1) - *number;
    let (numerator, denominator) = if is_low { low } else { high };
    if is_upper_half {
        (denominator - numerator, denominator)
    } else {
        (numerator, denominator)
    }
}

/// A fraction with a denominator of up to `digits` digits, which is more than three.
fn long_fraction(number: f64, digits: u32) -> (u64, u64) {
    const DENOMINATOR: u64 = 10_000_000;
    let limit = 10_u64.pow(digits) - 1;
    let mut fraction = ((0.5 + number * DENOMINATOR as f64).floor() as u64, DENOMINATOR);
    let shorten = |fraction: &mut (u64, u64), divisor: u64| {
        if divisor > 1 {
            *fraction = (fraction.0 / divisor, fraction.1 / divisor);
        }
    };
    let divisor = greatest_common_divisor(fraction.1, fraction.0);
    shorten(&mut fraction, divisor);
    if fraction.1 > limit {
        let divisor = rounded_common_divisor(fraction.1, fraction.0);
        shorten(&mut fraction, divisor);
    }
    if fraction.1 > limit {
        fraction = ((0.5 + number * 10f64.powi(digits as i32)).floor() as u64, limit);
        let divisor = rounded_common_divisor(fraction.1, fraction.0);
        shorten(&mut fraction, divisor);
    }
    fraction
}

/// Puts the symbols of a section into the digits of a number, from right to left.
struct Filler<'a> {
    section: &'a Section,
    /// The number for `General`.
    number: f64,
    text: Vec<u8>,
    /// Where the next symbol goes: left of the digits that have a place.
    position: usize,
    /// The next symbol.
    symbol: usize,
    separates_thousands: bool,
}

impl<'a> Filler<'a> {
    fn new(section: &'a Section, number: f64, text: Vec<u8>) -> Self {
        Self {
            section,
            number,
            position: text.len(),
            text,
            symbol: section.symbols.len() - 1,
            separates_thousands: false,
        }
    }

    /// Goes on to the next symbol. Returns false if there is none.
    const fn step(&mut self) -> bool {
        let has_next = self.symbol > 0;
        if has_next {
            self.symbol -= 1;
        }
        has_next
    }

    fn insert(&mut self, bytes: &[u8]) {
        insert(&mut self.text, self.position, bytes);
    }

    fn insert_general(&mut self) {
        self.insert(&standard_magnitude(self.number));
    }

    /// Whether to write the separator that is the next symbol. The commas at the end that
    /// divide a number are not shown.
    fn shows_separator(&mut self) -> bool {
        let symbols = &self.section.symbols;
        let kind = |index: usize| symbols[index].kind;
        if !self.separates_thousands && self.symbol + 1 < symbols.len() {
            self.separates_thousands = self.symbol == 0
                || !matches!(kind(self.symbol - 1), SymbolKind::Digits | SymbolKind::Grouping)
                || kind(self.symbol + 1) == SymbolKind::Digits;
        }
        self.separates_thousands
    }

    fn start(&mut self) {
        self.separates_thousands = self.section.thousands == 0 && !self.section.has_general;
    }

    /// Fills the decimals up to the point. `is_whole` tells whether they are all zeros, which
    /// `0.--` shows as dashes.
    fn fill_decimals(&mut self, is_whole: bool) -> Result<()> {
        let section = self.section;
        let mut is_trailing = true;
        let mut is_filled = false;
        while self.symbol > 0 && section.symbols[self.symbol].kind != SymbolKind::DecimalPoint {
            let symbol = &section.symbols[self.symbol];
            match symbol.kind {
                SymbolKind::Blank => self.insert(b" "),
                SymbolKind::Text | SymbolKind::Currency | SymbolKind::Percent => self.insert(&symbol.text),
                SymbolKind::Grouping if section.thousands == 0 && !section.has_general => {
                    self.insert(&symbol.text);
                }
                SymbolKind::Digits => {
                    for &digit in symbol.text.iter().rev() {
                        self.position = self.position.checked_sub(1).ok_or(Unformattable)?;
                        let position = self.position;
                        is_trailing &= self.text[position] == b'0';
                        if !is_trailing {
                            continue;
                        }
                        match digit {
                            b'0' => is_filled = true,
                            b'-' => {
                                if is_whole {
                                    self.text[position] = b'-';
                                }
                                is_filled = true;
                            }
                            b'?' => {
                                self.text[position] = b' ';
                                is_filled = true;
                            }
                            _ if !is_filled => {
                                self.text.remove(position);
                            }
                            _ => {}
                        }
                    }
                }
                SymbolKind::Keyword(Keyword::CurrencyCode) => self.insert(b"USD"),
                SymbolKind::Keyword(Keyword::General) => self.insert_general(),
                _ => {}
            }
            self.symbol -= 1;
        }
        Ok(())
    }

    /// Fills an exponent, a denominator or a numerator, up to a symbol (`ImpNumberFill`).
    fn fill_until(&mut self, stop: SymbolKind) {
        self.start();
        self.position = self.text.len();
        let section = self.section;
        while self.symbol > 0 && section.symbols[self.symbol].kind != stop {
            let symbol = &section.symbols[self.symbol];
            match symbol.kind {
                SymbolKind::Fill => {}
                SymbolKind::Blank => {
                    self.insert(b" ");
                    self.position += 1;
                }
                SymbolKind::Grouping => {
                    if self.shows_separator() && self.position > 0 {
                        self.insert(&symbol.text);
                    }
                }
                SymbolKind::Digits => {
                    for &digit in symbol.text.iter().rev() {
                        self.fill_digit(digit);
                    }
                }
                SymbolKind::Keyword(Keyword::CurrencyCode) => self.insert(b"USD"),
                SymbolKind::Keyword(Keyword::General) => self.insert_general(),
                _ => self.insert(&symbol.text),
            }
            self.symbol -= 1;
        }
    }

    /// Passes a digit of the number, or fills up one that the number does not have.
    fn fill_digit(&mut self, digit: u8) {
        if self.position > 0 {
            self.position -= 1;
        } else {
            match digit {
                b'0' => self.text.insert(0, b'0'),
                b'?' => self.text.insert(0, b' '),
                _ => {}
            }
        }
    }

    /// Fills the digits before the point and all symbols left of them
    /// (`ImpNumberFillWithThousands`).
    fn fill_whole(&mut self, format_digits: usize) {
        self.start();
        let section = self.section;
        // The text that was inserted before the number.
        let mut leading = 0;
        let mut groups = Groups::default();
        loop {
            let symbol = &section.symbols[self.symbol];
            match symbol.kind {
                SymbolKind::DecimalPoint | SymbolKind::Text | SymbolKind::Currency | SymbolKind::Percent => {
                    if symbol.kind == SymbolKind::DecimalPoint {
                        groups.next = Groups::default().next;
                    }
                    self.insert(&symbol.text);
                    if self.position == 0 {
                        leading += symbol.text.len();
                    }
                }
                SymbolKind::Blank => self.insert(b" "),
                SymbolKind::Grouping => {
                    if self.shows_separator() {
                        if self.position > 0 {
                            self.insert(&symbol.text);
                        } else if groups.digits < format_digits {
                            match self.digit_before(self.symbol) {
                                Some(b'#') => {}
                                Some(b'?') => self.insert(b" "),
                                _ => self.insert(&symbol.text),
                            }
                        }
                        groups.next += GROUP_DIGITS;
                    }
                }
                SymbolKind::Digits => {
                    for &digit in symbol.text.iter().rev() {
                        groups.digits += 1;
                        self.fill_digit(digit);
                        // The number has more digits than the format.
                        if groups.digits == format_digits && self.position > 0 {
                            self.separate_groups(0, &mut groups);
                        }
                    }
                }
                SymbolKind::Keyword(Keyword::CurrencyCode) => self.insert(b"USD"),
                SymbolKind::Keyword(Keyword::General) => self.insert_general(),
                _ => {}
            }
            if !self.step() {
                break;
            }
        }
        if self.position > 0 {
            self.position += leading;
            self.separate_groups(leading, &mut groups);
        }
    }

    fn digit_before(&self, index: usize) -> Option<u8> {
        let symbol: &Symbol = &self.section.symbols[index.checked_sub(1)?];
        let is_digit = symbol.kind == SymbolKind::Digits;
        is_digit.then(|| symbol.text.last().copied()).flatten()
    }

    /// Passes the digits from `start` that the format has no place for, and separates them.
    fn separate_groups(&mut self, start: usize, groups: &mut Groups) {
        if self.section.is_grouped {
            while self.position > start {
                if groups.digits == groups.next {
                    self.insert(b",");
                    groups.next += GROUP_DIGITS;
                }
                groups.digits += 1;
                self.position -= 1;
            }
        } else {
            self.position = start;
        }
    }
}

const GROUP_DIGITS: usize = 3;

struct Groups {
    /// The digits so far, from the right.
    digits: usize,
    /// The number of digits before the next separator.
    next: usize,
}

impl Default for Groups {
    fn default() -> Self {
        Self {
            digits: 0,
            next: GROUP_DIGITS,
        }
    }
}
