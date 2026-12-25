//! Worksheet input: the cells of a sheet, the range and header it has, and its rows.

use std::io::BufRead;
use std::sync::Arc;

use roastedduck_common::{Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_types::{LogicalType, StringHeap, StringT, Vector};

use super::package::leading_number;
use super::xml::{Token, Xml};
use super::{MAX_COLUMNS, MAX_ROWS, column_name};

/// The longest text of a cell.
const MAX_CELL_SIZE: usize = 32_767;

/// A cell position; rows and columns count from 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CellPosition {
    pub(super) row: usize,
    pub(super) column: usize,
}

impl std::fmt::Display for CellPosition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{}", column_name(self.column), self.row)
    }
}

impl CellPosition {
    /// Reads a reference such as `A1` from the start of `text`; a missing column or row
    /// keeps its value of `default`. Returns the rest of the text too.
    fn parse(text: &str, default: Self) -> Option<(Self, &str)> {
        let letters = text.bytes().take_while(u8::is_ascii_uppercase).count();
        let (column, rest) = text.split_at(letters);
        let digits = if rest.starts_with(|c: char| c.is_ascii_digit() && c != '0') {
            rest.bytes().take_while(u8::is_ascii_digit).count()
        } else {
            0
        };
        if letters == 0 && digits == 0 {
            return None;
        }
        let (row, rest) = rest.split_at(digits);
        let mut position = default;
        if letters > 0 {
            position.column = column.bytes().fold(0, |number: usize, letter| {
                number
                    .saturating_mul(26)
                    .saturating_add(usize::from(letter - b'A') + 1)
            });
        }
        if digits > 0 {
            position.row = usize::try_from(leading_number(row)).unwrap_or(usize::MAX);
        }
        Some((position, rest))
    }
}

/// The cells from `begin` up to but not including the row and column of `end`.
#[derive(Clone, Copy, Debug)]
pub(super) struct CellRange {
    pub(super) begin: CellPosition,
    pub(super) end: CellPosition,
}

impl CellRange {
    /// Parses the `range` option, such as `A1:B2`, `A:B` or `1:10`.
    pub(super) fn parse(text: &str) -> Result<Self> {
        let parse = || {
            let first = CellPosition { row: 1, column: 1 };
            let last = CellPosition {
                row: MAX_ROWS,
                column: MAX_COLUMNS,
            };
            let (begin, rest) = CellPosition::parse(text, first)?;
            let (end, _) = CellPosition::parse(rest.strip_prefix(':')?, last)?;
            // More rows than Excel has are fine, more columns are not.
            let valid = begin.row <= end.row
                && begin.column <= end.column
                && end.column - begin.column <= MAX_COLUMNS;
            valid.then_some(Self {
                begin,
                end: CellPosition {
                    row: end.row.saturating_add(1),
                    column: end.column + 1,
                },
            })
        };
        parse().ok_or_else(|| Error::binder(format!("Invalid range '{text}' specified")))
    }

    pub(super) fn width(&self) -> usize {
        self.end.column - self.begin.column
    }

    fn contains_row(&self, row: usize) -> bool {
        (self.begin.row..self.end.row).contains(&row)
    }

    fn contains_column(&self, column: usize) -> bool {
        (self.begin.column..self.end.column).contains(&column)
    }
}

/// How a cell stores its value (its `t` attribute).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CellType {
    Number,
    Boolean,
    SharedString,
    InlineString,
    FormulaString,
    Date,
    Error,
    Unknown,
}

impl CellType {
    fn parse(text: &str) -> Self {
        match text {
            "s" => Self::SharedString,
            "str" => Self::FormulaString,
            "inlineStr" => Self::InlineString,
            _ => match text.as_bytes().first() {
                Some(b'n') => Self::Number,
                Some(b'b') => Self::Boolean,
                Some(b'd') => Self::Date,
                Some(b'e') => Self::Error,
                _ => Self::Unknown,
            },
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Cell {
    pub(super) position: CellPosition,
    pub(super) kind: CellType,
    pub(super) style: u64,
    /// The contents as stored: a shared string is an index.
    pub(super) data: String,
}

impl Cell {
    fn empty(position: CellPosition, kind: CellType) -> Self {
        Self {
            position,
            kind,
            style: 0,
            data: String::new(),
        }
    }

    /// The type of a column whose first value this is; `formats` are the types of the cell
    /// styles.
    pub(super) fn logical_type(&self, all_varchar: bool, formats: &[LogicalType]) -> Result<LogicalType> {
        if all_varchar {
            return Ok(LogicalType::VARCHAR);
        }
        if self.data.eq_ignore_ascii_case("true") || self.data.eq_ignore_ascii_case("false") {
            return Ok(LogicalType::BOOLEAN);
        }
        Ok(match self.kind {
            CellType::Number => usize::try_from(self.style)
                .ok()
                .and_then(|style| formats.get(style))
                .cloned()
                .unwrap_or(LogicalType::DOUBLE),
            CellType::Boolean => LogicalType::BOOLEAN,
            CellType::SharedString | CellType::InlineString | CellType::FormulaString | CellType::Error => {
                LogicalType::VARCHAR
            }
            CellType::Date => LogicalType::DATE,
            CellType::Unknown => return Err(Error::binder("Unknown cell type in xlsx file")),
        })
    }
}

/// What [`SheetParser::next`] arrived at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SheetEvent {
    BeginRow,
    Cell,
    EndRow,
    /// The sheet has no more rows.
    End,
}

/// Where [`SheetParser`] is in the nesting of elements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Start,
    SheetData,
    Row,
    Cell,
    Value,
    InlineString,
    InlineText,
}

/// Goes through the rows and cells of a worksheet.
pub(super) struct SheetParser<R> {
    xml: Xml<R>,
    state: State,
    /// The current cell; its position tells the current row between cells too.
    cell: Cell,
}

impl<R: BufRead> SheetParser<R> {
    pub(super) fn new(xml: Xml<R>) -> Self {
        Self {
            xml,
            state: State::Start,
            cell: Cell::empty(CellPosition { row: 0, column: 0 }, CellType::Number),
        }
    }

    pub(super) fn position(&self) -> u64 {
        self.xml.position()
    }

    fn next(&mut self) -> Result<SheetEvent> {
        loop {
            match self.xml.next()? {
                Token::Start(tag) => match (self.state, tag.name()) {
                    (State::Start, "sheetData") => self.state = State::SheetData,
                    (State::SheetData, "row") => {
                        self.state = State::Row;
                        let position = &mut self.cell.position;
                        position.column = 0;
                        position.row += 1;
                        for attribute in tag.attributes() {
                            let (key, value) = attribute?;
                            if key == "r" {
                                position.row = usize::try_from(leading_number(&value)).unwrap_or(usize::MAX);
                            }
                        }
                        return Ok(SheetEvent::BeginRow);
                    }
                    (State::Row, "c") => {
                        self.state = State::Cell;
                        let cell = &mut self.cell;
                        cell.data.clear();
                        cell.kind = CellType::Number;
                        cell.style = 0;
                        let mut column = cell.position.column + 1;
                        for attribute in tag.attributes() {
                            let (key, value) = attribute?;
                            match key {
                                "t" => cell.kind = CellType::parse(&value),
                                "s" => cell.style = leading_number(&value),
                                "r" => {
                                    let default = CellPosition { row: 1, column: 1 };
                                    let (reference, _) =
                                        CellPosition::parse(&value, default).ok_or_else(|| {
                                            Error::invalid_input(format!(
                                                "Invalid cell reference in sheet: {value}"
                                            ))
                                        })?;
                                    if reference.row != cell.position.row {
                                        return Err(Error::invalid_input(
                                            "Cell reference does not match row reference in sheet",
                                        ));
                                    }
                                    column = reference.column;
                                }
                                _ => {}
                            }
                        }
                        cell.position.column = column;
                    }
                    (State::Cell, "v") => self.state = State::Value,
                    (State::Cell, "is") => self.state = State::InlineString,
                    (State::InlineString, "t") => self.state = State::InlineText,
                    _ => {}
                },
                Token::Text(text) => {
                    if matches!(self.state, State::Value | State::InlineText) {
                        if self.cell.data.len() + text.len() > MAX_CELL_SIZE * 2 {
                            return Err(Error::invalid_input(
                                "XLSX: Cell data too large (is the file corrupted?)",
                            ));
                        }
                        self.cell.data.push_str(&text);
                    }
                }
                Token::End(tag) => match (self.state, tag.name()) {
                    (State::SheetData, "sheetData") => return Ok(SheetEvent::End),
                    (State::Row, "row") => {
                        self.state = State::SheetData;
                        return Ok(SheetEvent::EndRow);
                    }
                    (State::Cell, "c") => {
                        self.state = State::Row;
                        return Ok(SheetEvent::Cell);
                    }
                    (State::Value, "v") | (State::InlineString, "is") => self.state = State::Cell,
                    (State::InlineText, "t") => self.state = State::InlineString,
                    _ => {}
                },
                Token::Other => {}
                Token::Done => return Ok(SheetEvent::End),
            }
        }
    }

    /// The columns of the first run of filled cells in the first row that has one, and
    /// the rows from there on.
    pub(super) fn sniff_range(&mut self) -> Result<CellRange> {
        let mut columns: Option<(usize, usize)> = None;
        let mut run_ended = false;
        loop {
            match self.next()? {
                SheetEvent::Cell => {
                    let column = self.cell.position.column;
                    match &mut columns {
                        _ if run_ended => {}
                        None if !self.cell.data.is_empty() => columns = Some((column, column)),
                        None => {}
                        Some(_) if self.cell.data.is_empty() => run_ended = true,
                        Some((_, last)) => *last = column,
                    }
                }
                SheetEvent::EndRow => {
                    if let Some((first, last)) = columns {
                        return Ok(CellRange {
                            begin: CellPosition {
                                row: self.cell.position.row,
                                column: first,
                            },
                            end: CellPosition {
                                row: usize::MAX,
                                column: last + 1,
                            },
                        });
                    }
                }
                SheetEvent::BeginRow => {}
                SheetEvent::End => {
                    return Ok(CellRange {
                        begin: CellPosition { row: 1, column: 1 },
                        end: CellPosition {
                            row: usize::MAX,
                            column: MAX_COLUMNS,
                        },
                    });
                }
            }
        }
    }

    /// The cells of the next row of `range`, with cells of `default_type` for missing ones.
    fn next_row(&mut self, range: &CellRange, default_type: CellType) -> Result<Option<Vec<Cell>>> {
        let mut cells: Vec<Cell> = Vec::new();
        let pad = |cells: &mut Vec<Cell>, row: usize, end: usize| {
            let start = cells
                .last()
                .map_or(range.begin.column, |cell| cell.position.column + 1);
            cells.extend((start..end).map(|column| Cell::empty(CellPosition { row, column }, default_type)));
        };
        loop {
            match self.next()? {
                SheetEvent::BeginRow => cells.clear(),
                SheetEvent::Cell => {
                    let position = self.cell.position;
                    if range.contains_row(position.row) && range.contains_column(position.column) {
                        pad(&mut cells, position.row, position.column);
                        cells.push(self.cell.clone());
                    }
                }
                SheetEvent::EndRow => {
                    let row = self.cell.position.row;
                    if range.contains_row(row) {
                        pad(&mut cells, row, range.end.column);
                        return Ok(Some(cells));
                    }
                }
                SheetEvent::End => return Ok(None),
            }
        }
    }

    /// Finds the names of the columns of `range`, and the cells their types come from.
    pub(super) fn sniff_header(
        &mut self,
        mut range: CellRange,
        header: Option<bool>,
        is_explicit_range: bool,
        default_type: CellType,
    ) -> Result<Header> {
        let Some(first) = self.next_row(&range, default_type)? else {
            if !is_explicit_range {
                return Err(Error::binder("No rows found in xlsx file"));
            }
            let row = range.begin.row;
            let positions = (range.begin.column..range.end.column).map(|column| CellPosition { row, column });
            return Ok(Header {
                names: positions
                    .clone()
                    .map(|position| Cell {
                        data: position.to_string(),
                        ..Cell::empty(position, default_type)
                    })
                    .collect(),
                samples: positions
                    .map(|position| Cell::empty(position, default_type))
                    .collect(),
                range,
            });
        };
        let has_header = header.unwrap_or_else(|| {
            first.iter().all(|cell| {
                matches!(cell.kind, CellType::SharedString | CellType::InlineString) && !cell.data.is_empty()
            })
        });
        if !has_header {
            let name = |cell: &Cell| {
                if is_explicit_range {
                    column_name(cell.position.column)
                } else {
                    cell.position.to_string()
                }
            };
            return Ok(Header {
                names: first
                    .iter()
                    .map(|cell| Cell {
                        data: name(cell),
                        ..Cell::empty(cell.position, CellType::InlineString)
                    })
                    .collect(),
                samples: first,
                range,
            });
        }
        // The parser is still at the row of the header.
        range.begin.row = self.cell.position.row + 1;
        let samples = self.next_row(&range, default_type)?.unwrap_or_else(|| {
            // A header without any rows still makes a (then empty) table.
            first
                .iter()
                .map(|cell| Cell::empty(cell.position, default_type))
                .collect()
        });
        Ok(Header {
            names: first,
            samples,
            range,
        })
    }
}

/// What [`SheetParser::sniff_header`] found.
pub(super) struct Header {
    /// The cells that hold the names of the columns.
    pub(super) names: Vec<Cell>,
    /// The cells of the first row of values.
    pub(super) samples: Vec<Cell>,
    /// The range of the values.
    pub(super) range: CellRange,
}

/// The shared strings of a workbook, which cells refer to by index.
#[derive(Default)]
pub(super) struct SharedStrings {
    heap: Arc<StringHeap>,
    strings: Vec<StringT>,
}

impl SharedStrings {
    /// Reads `xl/sharedStrings.xml`.
    pub(super) fn read(xml: &mut Xml<impl BufRead>) -> Result<Self> {
        let mut heap = StringHeap::default();
        let mut strings = Vec::new();
        for_each_shared_string(xml, |string| {
            strings.push(heap.add(string.as_bytes()));
            true
        })?;
        Ok(Self {
            heap: Arc::new(heap),
            strings,
        })
    }
}

/// Calls `visit` with the shared strings in order until it returns false.
pub(super) fn for_each_shared_string(
    xml: &mut Xml<impl BufRead>,
    mut visit: impl FnMut(&str) -> bool,
) -> Result<()> {
    let mut string = String::new();
    let mut in_text = false;
    // The pronunciation of a text is no part of it.
    let mut in_phonetic = false;
    loop {
        match xml.next()? {
            Token::Start(tag) => match tag.name() {
                "rPh" => in_phonetic = true,
                "t" => in_text = !in_phonetic,
                _ => {}
            },
            Token::Text(text) if in_text => string.push_str(&text),
            Token::End(tag) => match tag.name() {
                "rPh" => in_phonetic = false,
                "t" => in_text = false,
                "si" => {
                    if !visit(&string) {
                        return Ok(());
                    }
                    string.clear();
                }
                _ => {}
            },
            Token::Done => return Ok(()),
            _ => {}
        }
    }
}

pub(super) fn shared_string_error(index: &str) -> Error {
    super::error(format!("Invalid shared string index '{index}'"))
}

/// Some rows of a sheet as the text of their cells.
pub(super) struct Rows {
    pub(super) columns: Vec<Vector>,
    /// The sheet row of each row.
    pub(super) numbers: Vec<usize>,
}

/// Reads the rows of a range of a sheet.
pub(super) struct SheetScan<R> {
    parser: SheetParser<R>,
    strings: SharedStrings,
    range: CellRange,
    stop_at_empty: bool,
    /// Whether rows up to the end of the range follow those of the sheet.
    fill_range: bool,
    /// The last row that was read.
    last_row: usize,
    /// The row to be read next: those before it are missing in the sheet.
    next_row: usize,
    in_range: bool,
    is_row_empty: bool,
    is_done: bool,
}

impl<R: BufRead> SheetScan<R> {
    pub(super) fn new(
        parser: SheetParser<R>,
        strings: SharedStrings,
        range: CellRange,
        stop_at_empty: bool,
        fill_range: bool,
    ) -> Self {
        Self {
            parser,
            strings,
            range,
            stop_at_empty,
            fill_range: fill_range && !stop_at_empty,
            last_row: range.begin.row - 1,
            next_row: range.begin.row,
            in_range: false,
            is_row_empty: true,
            is_done: false,
        }
    }

    /// How many bytes of the sheet were read.
    pub(super) fn position(&self) -> u64 {
        self.parser.position()
    }

    /// The next rows, at most a vector of them; none at the end.
    pub(super) fn read(&mut self) -> Result<Rows> {
        let width = self.range.width();
        let mut columns: Vec<Vector> = (0..width)
            .map(|_| Vector::flat(LogicalType::VARCHAR, STANDARD_VECTOR_SIZE))
            .collect();
        for column in &mut columns {
            column.add_shared_heap(Arc::clone(&self.strings.heap));
        }
        let mut numbers = Vec::new();
        // The number of rows up to the last one with a value, for each column.
        let mut filled = vec![0; width];
        while numbers.len() < STANDARD_VECTOR_SIZE {
            let row = numbers.len();
            // Rows missing before the current one, or at the end of the range.
            if self.last_row + 1 < self.next_row {
                self.last_row += 1;
                numbers.push(self.last_row);
                for column in &mut columns {
                    column.set_null(row);
                }
                continue;
            }
            if self.is_done {
                break;
            }
            match self.parser.next()? {
                SheetEvent::BeginRow => {
                    let number = self.parser.cell.position.row;
                    self.in_range = self.range.contains_row(number);
                    if self.in_range {
                        self.is_row_empty = true;
                        self.next_row = number;
                        if self.stop_at_empty && self.last_row + 1 < number {
                            self.last_row = number;
                            self.is_done = true;
                        }
                    }
                }
                SheetEvent::Cell => {
                    let cell = &self.parser.cell;
                    if !self.in_range || !self.range.contains_column(cell.position.column) {
                        continue;
                    }
                    let index = cell.position.column - self.range.begin.column;
                    let column = &mut columns[index];
                    let value = match cell.kind {
                        CellType::SharedString => Some(
                            usize::try_from(leading_number(&cell.data))
                                .ok()
                                .and_then(|string| self.strings.strings.get(string))
                                .copied()
                                .ok_or_else(|| shared_string_error(&cell.data))?,
                        ),
                        kind if cell.data.is_empty() && kind != CellType::InlineString => None,
                        _ => Some(column.add_string(cell.data.as_bytes())),
                    };
                    if let Some(value) = value {
                        column.values_mut::<StringT>()[row] = value;
                        filled[index] = row + 1;
                    }
                    self.is_row_empty &= cell.data.is_empty();
                }
                SheetEvent::EndRow if self.in_range => {
                    self.last_row = self.parser.cell.position.row;
                    if self.stop_at_empty && self.is_row_empty {
                        self.is_done = true;
                        break;
                    }
                    numbers.push(self.last_row);
                    for (column, filled) in columns.iter_mut().zip(&filled) {
                        if *filled <= row {
                            column.set_null(row);
                        }
                    }
                }
                SheetEvent::EndRow => {}
                SheetEvent::End => {
                    self.is_done = true;
                    if self.fill_range {
                        self.next_row = self.range.end.row;
                    }
                }
            }
        }
        Ok(Rows { columns, numbers })
    }
}
