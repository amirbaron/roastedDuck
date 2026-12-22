//! The number formats of `text()`: a port of the formatter that DuckDB takes from Apache
//! `OpenOffice` (`numformat/nf_zformat.cpp`), with its en-US settings. It is licensed under the
//! Apache License 2.0; see `THIRD_PARTY_NOTICES.md`.

mod date;
mod decimal;
mod limit;
mod render;
mod scan;

use scan::{Section, SectionKind};

/// A format code that `DuckDB` gives up on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Unformattable;

type Result<T> = std::result::Result<T, Unformattable>;

fn byte_at(code: &[u8], position: usize) -> Result<u8> {
    code.get(position).copied().ok_or(Unformattable)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operator {
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
}

/// When a section applies; always, if it has no operator.
#[derive(Clone, Copy, Debug, Default)]
struct Condition {
    operator: Option<Operator>,
    limit: f64,
}

impl Condition {
    #[allow(clippy::float_cmp, reason = "the exact comparison is the condition")]
    fn holds(self, number: f64) -> bool {
        match self.operator {
            None => true,
            Some(Operator::Equal) => number == self.limit,
            Some(Operator::NotEqual) => number != self.limit,
            Some(Operator::Less) => number < self.limit,
            Some(Operator::LessOrEqual) => number <= self.limit,
            Some(Operator::Greater) => number > self.limit,
            Some(Operator::GreaterOrEqual) => number >= self.limit,
        }
    }
}

/// What the next part of a format code is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Section,
    /// The start of a condition such as `[>=100]`.
    Condition(Operator),
    /// A color or a language in brackets, which change nothing.
    Prefix,
    Mistake,
}

/// Longer codes are rejected. DuckDB never returns from some of them.
const MAX_CODE_LENGTH: usize = 65_535;
/// A fourth section is for text.
const MAX_SECTIONS: usize = 4;

/// A parsed number format.
#[derive(Debug)]
pub(super) struct NumberFormat {
    /// The sections for numbers. One that is empty or wrong is `None`, and formats as nothing.
    sections: [Option<Section>; 3],
    conditions: [Condition; 2],
    /// Whether all sections are for text (`@`).
    is_text: bool,
}

impl NumberFormat {
    pub(super) fn parse(code: &[u8]) -> Result<Self> {
        if code.len() > MAX_CODE_LENGTH {
            return Err(Unformattable);
        }
        let mut parser = Parser {
            code: code.to_vec(),
            position: 0,
        };
        let mut sections: [Option<Section>; MAX_SECTIONS] = Default::default();
        let mut conditions = [Condition::default(); 2];
        let mut count = 0;
        let mut has_condition = false;
        let mut is_wrong = false;
        let mut ends_with_separator = false;
        while count < MAX_SECTIONS && !is_wrong {
            let index = count;
            count += 1;
            let Some(text) = parser.next_section(index, &mut has_condition, &mut conditions)? else {
                is_wrong = true;
                break;
            };
            if let Some(condition) = index.checked_sub(1).and_then(|index| conditions.get_mut(index)) {
                let default = if index == 1 {
                    Operator::Greater
                } else {
                    Operator::Less
                };
                condition.operator.get_or_insert(default);
            }
            if text.is_empty() {
                ends_with_separator = parser.code.last() == Some(&b';');
            } else {
                ends_with_separator = text.last() == Some(&b';');
                sections[index] = scan::scan(&text)?;
                is_wrong = sections[index].is_none();
            }
            if parser.position == parser.code.len() {
                break;
            }
        }

        let [first, second, third, _] = &mut sections;
        let is_for_text = |section: &Section| section.kind == SectionKind::Text;
        let is_text = first.as_ref().is_some_and(is_for_text)
            && second.as_ref().is_none_or(is_for_text)
            && third.as_ref().is_none_or(is_for_text);
        // A condition without a format, and the numbers that no condition covers.
        if has_condition && !is_wrong && !ends_with_separator {
            let is_general = |section: &Section| section.has_general && section.symbols.len() == 1;
            let missing = match count {
                1 if first.is_none() => Some(first),
                1 if !first.as_ref().is_some_and(is_general) => Some(second),
                2 if conditions[1].operator.is_some() => Some(third),
                _ => None,
            };
            if let Some(missing) = missing {
                *missing = scan::scan(b"General")?;
            }
        }
        let [first, second, third, _] = sections;
        if third.is_none()
            && conditions[0].operator == Some(Operator::Greater)
            && conditions[1].operator.is_none()
            && conditions[0].limit == 0.0
            && conditions[1].limit == 0.0
        {
            conditions[0].operator = Some(Operator::GreaterOrEqual);
        }
        Ok(Self {
            sections: [first, second, third],
            conditions,
            is_text,
        })
    }

    pub(super) fn format(&self, number: f64) -> Result<Vec<u8>> {
        if self.is_text {
            return Ok(render::standard(number));
        }
        let index = self
            .conditions
            .iter()
            .position(|condition| condition.holds(number))
            .unwrap_or(2);
        let Some(section) = &self.sections[index] else {
            return Ok(Vec::new());
        };
        let number = if number < 0.0 && self.is_for_negatives(index) {
            -number
        } else {
            number
        };
        render::render(section, number, index == 0)
    }

    /// Whether a section is the one for negative numbers, which has its own sign.
    fn is_for_negatives(&self, index: usize) -> bool {
        use Operator::{Equal, Greater, GreaterOrEqual, Less, LessOrEqual};
        let [first, second] = self.conditions;
        if first.limit != 0.0 || second.limit != 0.0 {
            return false;
        }
        let operators = (first.operator, second.operator);
        match index {
            0 => matches!(
                operators,
                (Some(Less), None | Some(Greater | Equal | GreaterOrEqual))
                    | (Some(LessOrEqual), None | Some(Greater))
            ),
            1 => matches!(
                operators,
                (Some(GreaterOrEqual) | None, None) | (Some(Greater), Some(Less))
            ),
            _ => false,
        }
    }
}

struct Parser {
    code: Vec<u8>,
    position: usize,
}

impl Parser {
    /// The text of a section behind its conditions and prefixes, or `None` if these are wrong.
    fn next_section(
        &mut self,
        index: usize,
        has_condition: &mut bool,
        conditions: &mut [Condition; 2],
    ) -> Result<Option<Vec<u8>>> {
        loop {
            let (part, text) = self.next_part()?;
            match part {
                Part::Section => return Ok(Some(text)),
                Part::Mistake => return Ok(None),
                Part::Prefix => {
                    if self.position == self.code.len() && self.code.last() != Some(&b']') {
                        self.code.push(b']');
                        self.position += 1;
                    }
                }
                Part::Condition(operator) => {
                    if index > 1 || *has_condition != (index == 1) {
                        return Ok(None);
                    }
                    *has_condition = true;
                    let rest = &self.code[self.position..];
                    let length = rest.iter().position(|&byte| byte == b']').ok_or(Unformattable)?;
                    let limit: Vec<u8> = rest[..length]
                        .iter()
                        .copied()
                        .filter(|&byte| byte != b' ')
                        .collect();
                    self.position += length + 1;
                    conditions[index] = Condition {
                        operator: Some(operator),
                        limit: limit::parse(&limit).unwrap_or(0.0),
                    };
                }
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.code.get(self.position).copied()
    }

    fn peek_after_blanks(&mut self) -> Option<u8> {
        while self.peek() == Some(b' ') {
            self.code.remove(self.position);
        }
        self.peek()
    }

    fn next_part(&mut self) -> Result<(Part, Vec<u8>)> {
        match self.peek_after_blanks() {
            Some(b'[') => {
                self.position += 1;
                self.next_bracket()
            }
            Some(b']') => {
                self.position += 1;
                Ok((Part::Mistake, Vec::new()))
            }
            _ => Ok((Part::Section, self.rest_of_section(Vec::new()))),
        }
    }

    /// What follows an opening bracket.
    fn next_bracket(&mut self) -> Result<(Part, Vec<u8>)> {
        let Some(byte) = self.peek_after_blanks() else {
            return Ok((Part::Section, b"[".to_vec()));
        };
        self.position += 1;
        Ok(match byte {
            b'<' | b'>' | b'=' => (self.next_operator(byte), Vec::new()),
            b'$' if byte_at(&self.code, self.position)? == b'-' => {
                (Part::Prefix, self.rest_of_bracket(b"$".to_vec()))
            }
            b'$' | b'~' => (Part::Section, self.rest_of_section(vec![b'[', byte])),
            _ if is_time_unit(byte) => self.next_elapsed_unit(byte),
            _ => (Part::Prefix, self.rest_of_bracket(vec![byte])),
        })
    }

    /// `[h]` or `[hh]`. Anything else is a prefix, but one of these letters makes a section of it.
    fn next_elapsed_unit(&mut self, unit: u8) -> (Part, Vec<u8>) {
        let mut text = vec![b'[', unit];
        while let Some(byte) = self.peek() {
            self.position += 1;
            text.push(byte);
            if byte == b']' {
                return (Part::Section, self.rest_of_section(text));
            }
            let is_unit = is_time_unit(byte);
            if !is_unit || byte != unit || text.len() > 3 {
                text.remove(0);
                let part = if is_unit { Part::Section } else { Part::Prefix };
                return (part, self.rest_of_bracket(text));
            }
        }
        (Part::Section, text)
    }

    fn next_operator(&mut self, first: u8) -> Part {
        let mut operator = match first {
            b'<' => Operator::Less,
            b'>' => Operator::Greater,
            _ => Operator::Equal,
        };
        while let Some(byte @ (b'<' | b'>' | b'=')) = self.peek_after_blanks() {
            self.position += 1;
            operator = match (operator, byte) {
                (Operator::Less, b'>') => return Part::Condition(Operator::NotEqual),
                (Operator::Less, b'=') => Operator::LessOrEqual,
                (Operator::Greater, b'=') => Operator::GreaterOrEqual,
                _ => return Part::Mistake,
            };
        }
        Part::Condition(operator)
    }

    fn rest_of_bracket(&mut self, mut text: Vec<u8>) -> Vec<u8> {
        while let Some(byte) = self.peek() {
            self.position += 1;
            if byte == b']' {
                break;
            }
            text.push(byte);
        }
        text
    }

    /// Reads up to a semicolon, also one in quotes, but not one at the start of the code.
    fn rest_of_section(&mut self, mut text: Vec<u8>) -> Vec<u8> {
        while let Some(byte) = self.peek() {
            self.position += 1;
            if byte == b';' && self.position > 1 && !self.is_escaped(self.position - 1) {
                break;
            }
            text.push(byte);
        }
        text
    }

    /// Whether an odd number of `*`, `\` and `_` stands before a position. The first character
    /// of the code does not count.
    fn is_escaped(&self, position: usize) -> bool {
        let earlier = self.code[1..position].iter().rev();
        let escapes = earlier.take_while(|byte| matches!(byte, b'*' | b'\\' | b'_'));
        escapes.count() % 2 == 1
    }
}

const fn is_time_unit(byte: u8) -> bool {
    matches!(byte.to_ascii_uppercase(), b'H' | b'M' | b'S')
}

#[cfg(test)]
mod tests {
    use super::{NumberFormat, Unformattable};

    fn text(number: f64, code: &str) -> Result<String, Unformattable> {
        let text = NumberFormat::parse(code.as_bytes())?.format(number)?;
        String::from_utf8(text).map_err(|_| Unformattable)
    }

    /// The answers of DuckDB 2.0.1.
    #[test]
    fn numbers_have_the_text_of_duckdb() {
        let cases = [
            (5.5, "0", "6"),
            (-0.4, "0", "-0"),
            (0.0, "#", ""),
            (0.0, "0", "0"),
            (1234.567, "#,##0.00", "1,234.57"),
            (-1234.567, "#,##0.00;(#,##0.00)", "(1,234.57)"),
            (1_234_567.0, "#,##0,", "1,235"),
            (1_234_567.0, r#"0.0,,"M""#, "1.2M"),
            (0.256, "0.0%", "25.6%"),
            (1234.5, "0.00E+00", "1.23E+03"),
            (1234.5, "##0.0E+0", "123.5E+1"),
            (0.000123, "0.0E-0", "1.2E-4"),
            (1.0 / 3.0, "# ?/?", " 1/3"),
            (3.14159265, "# ??/??", "3 14/99"),
            (5.75, "0/4", "23/4"),
            (0.123456, "# ????/????", "   10/  81"),
            (1.0, "# ?/?", "1    "),
            (5.5, "$#,##0.00", "$5.50"),
            (-5.5, "[$€-407] 0.0", "-€ 5.5"),
            (5.0, "0.--", "5.--"),
            (5.5, "0.--", "5.50"),
            (5.5, "0.0?", "5.5 "),
            (5.5, "0.0#", "5.5"),
            (1e20, "0", "100000000000000000000"),
            (12_345_678_901.0, "###-####", "1234567-8901"),
            (5_551_234.0, "[<=9999999]###-####;(###) ###-####", "555-1234"),
            (
                8_005_551_234.0,
                "[<=9999999]###-####;(###) ###-####",
                "(800) 555-1234",
            ),
            (3.0, "[>5]0.0", "3"),
            (7.0, "[>5]0.0", "7.0"),
            (3.0, r#"[=3]"three";0"#, "three"),
            (0.0, r#"0;-0;"zero""#, "zero"),
            (43_831.75, "yyyy-mm-dd hh:mm", "2020-01-01 18:00"),
            (43_831.75, "d mmm yy, h AM/PM", "1 Jan 20, 6 PM"),
            (43_831.0, "dddd, mmmm d", "Wednesday, January 1"),
            (43_831.0, "mmmmm Q QQ WW", "J Q1 1st quarter 1"),
            (43_831.0, "NNNN d.m.", "Wednesday,  1.1."),
            (43_831.0, r#"EE E" "G"#, "2020 20 BC"),
            (60.0, "yyyy-mm-dd", "1900-02-28"),
            (-1.0, "yyyy-mm-dd", "1899-12-29"),
            (1_000_000_000.0, "yyyy-mm-dd", "9999-12-31"),
            (43_831.999999999, "yyyy-mm-dd hh:mm:ss", "2020-01-02 00:00:00"),
            (1.5, "[h]:mm:ss", "36:00:00"),
            (-1.5, "[h]:mm", "-36:00"),
            (1.5, "[mm]", "2160"),
            (0.0001, "[ss].00", "08.64"),
            (-1.25, "h:mm", "18:00"),
            (0.123456, "mm:ss.000", "57:46.598"),
            (43_831.5, "General", "43831.5"),
            (-5.5, "General", "-5.5"),
            (1e16, "General", "1.00E+016"),
            (5.5, r#""a;b" 0"#, r#""a"#),
            (5.5, r#"0 \;"#, "6 ;"),
            (5.5, "_(0_)", " 6 "),
            (5.5, "*x0", "6"),
            (5.5, "foo", "foo"),
            (5.5, "0foo;", "6foo"),
            (5.5, "", ""),
            (5.5, "0.0.0", "5.5.0"),
            (5.5, "#*", "6"),
            (100_000_000_000.0, "[h]", "###"),
            (5.5, "[hhh]0", "1212"),
            (f64::NAN, "0.00", "N.aN"),
            (f64::INFINITY, "General", "INF"),
        ];
        for (number, code, expected) in cases {
            assert_eq!(text(number, code).as_deref(), Ok(expected), "{number} as {code}");
        }
    }

    #[test]
    fn codes_that_duckdb_gives_up_on_are_errors() {
        for code in ["[>5", "foo/", "E"] {
            assert_eq!(text(5.5, code), Err(Unformattable), "{code}");
        }
        assert_eq!(text(5.5, &"0".repeat(70_000)), Err(Unformattable));
    }

    /// DuckDB prints wrong characters for these.
    #[test]
    fn negative_numbers_and_large_counts_are_readable() {
        for (number, code, expected) in [
            (-5.5, "@", "-5.5"),
            (-0.001, "@", "0"),
            (-1e20, "@", "-1.00E+020"),
            (29_643.75, "[s]", "2561220000"),
            (3e9, "?/?", "3000000000/1"),
        ] {
            assert_eq!(text(number, code).as_deref(), Ok(expected), "{number} as {code}");
        }
        assert_eq!(text(1e300, "0").map(|text| text.len()), Ok(301));
    }
}
