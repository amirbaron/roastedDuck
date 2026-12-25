//! The ZIP package of a workbook and the metadata parts its readers and writers share.

use std::io::{BufReader, Read, Seek, SeekFrom, Take};

use flate2::read::DeflateDecoder;
use roastedduck_common::profiling::TrackedReader;
use roastedduck_common::{Error, Result};
use roastedduck_function::file_system;
use roastedduck_function::registered_files::{self, Cursor};
use zip::result::ZipError;
use zip::{CompressionMethod, ZipArchive};

use super::io_error;
use super::xml::{Token, Xml, attribute};

/// What entry readers read at a time.
pub(super) const BUFFER_SIZE: usize = 64 * 1024;

trait File: Read + Seek + Send {}
impl<T: Read + Seek + Send> File for T {}

/// The file of a workbook; the running query counts its reads.
pub(super) struct Input(TrackedReader<Box<dyn File>>);

impl Input {
    fn open(path: &[u8]) -> Result<Self> {
        file_system::verify_can_access_file(path)?;
        let file: Box<dyn File> = if let Some(fs) = registered_files::lookup(path) {
            Box::new(Cursor::new(fs.open(path, false)?))
        } else {
            Box::new(
                std::fs::File::open(file_system::local_reader_path(path)?)
                    .map_err(|error| roastedduck_csv::buffer::open_error(path, &error))?,
            )
        };
        Ok(Self(TrackedReader(file)))
    }
}

impl Read for Input {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buffer)
    }
}

impl Seek for Input {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        self.0.0.seek(position)
    }
}

/// The uncompressed contents of one entry, read from the start (DuckDB reads a worksheet
/// without its checksum too).
pub(super) enum Entry {
    Stored(Take<BufReader<Input>>),
    Deflated(Take<DeflateDecoder<Take<BufReader<Input>>>>),
}

impl Read for Entry {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Stored(data) => data.read(buffer),
            Self::Deflated(data) => data.read(buffer),
        }
    }
}

/// An open workbook file.
pub(super) struct Package {
    archive: ZipArchive<BufReader<Input>>,
}

impl Package {
    pub(super) fn open(path: &[u8]) -> Result<Self> {
        let archive = ZipArchive::new(BufReader::new(Input::open(path)?)).map_err(|error| match error {
            ZipError::Io(error) => io_error(&error),
            _ => super::error("Failed to open zip for reading"),
        })?;
        Ok(Self { archive })
    }

    /// Of several entries of a name, the last one counts.
    pub(super) fn index(&self, name: &str) -> Option<usize> {
        self.archive.index_for_name(name)
    }

    /// The entry `name` parsed as XML, if there is one.
    pub(super) fn xml(&mut self, name: &str) -> Result<Option<Xml<impl std::io::BufRead + '_>>> {
        let Some(index) = self.index(name) else {
            return Ok(None);
        };
        let entry = self.archive.by_index(index).map_err(zip_error)?;
        Ok(Some(Xml::new(BufReader::with_capacity(BUFFER_SIZE, entry))))
    }

    /// The entry `name` parsed as XML; without it, the workbook cannot be read.
    pub(super) fn required_xml(&mut self, name: &str) -> Result<Xml<impl std::io::BufRead + '_>> {
        self.xml(name)?
            .ok_or_else(|| Error::binder(format!("No {name} found in xlsx file")))
    }

    /// The contents of the entry `name`.
    pub(super) fn text(&mut self, name: &str) -> Result<String> {
        let index = self
            .index(name)
            .ok_or_else(|| super::error(format!("Required entry '{name}' not found in xlsx file")))?;
        let mut text = String::new();
        self.archive
            .by_index(index)
            .map_err(zip_error)?
            .read_to_string(&mut text)
            .map_err(|error| io_error(&error))?;
        Ok(text)
    }

    /// Reads the entry `name` with a reader that owns the file, and tells its size.
    pub(super) fn into_entry(mut self, name: &str) -> Result<Option<(Entry, u64)>> {
        let Some(index) = self.index(name) else {
            return Ok(None);
        };
        let (start, compressed_size, size, compression) = {
            let entry = self.archive.by_index(index).map_err(zip_error)?;
            let start = entry
                .data_start()
                .ok_or_else(|| super::error("Failed to read entry"))?;
            (start, entry.compressed_size(), entry.size(), entry.compression())
        };
        let mut file = self.archive.into_inner();
        file.seek(SeekFrom::Start(start))
            .map_err(|error| io_error(&error))?;
        let data = file.take(compressed_size);
        let entry = match compression {
            CompressionMethod::Stored => Entry::Stored(data),
            CompressionMethod::Deflated => Entry::Deflated(DeflateDecoder::new(data).take(size)),
            _ => return Err(super::error("Failed to read entry")),
        };
        Ok(Some((entry, size)))
    }

    pub(super) fn archive(&mut self) -> &mut ZipArchive<BufReader<Input>> {
        &mut self.archive
    }
}

pub(super) fn zip_error(error: ZipError) -> Error {
    match error {
        ZipError::Io(error) => io_error(&error),
        error => super::error(error.to_string()),
    }
}

/// A sheet listed in `xl/workbook.xml`.
#[derive(Debug)]
pub(super) struct Sheet {
    pub(super) name: String,
    pub(super) relation: String,
    pub(super) id: Option<String>,
}

#[derive(Debug, Default)]
pub(super) struct Workbook {
    pub(super) sheets: Vec<Sheet>,
    /// Whether dates count from 1904 instead of 1900.
    pub(super) date_1904: bool,
}

/// Reads `xl/workbook.xml`.
pub(super) fn workbook(xml: &mut Xml<impl std::io::BufRead>) -> Result<Workbook> {
    let mut workbook = Workbook::default();
    loop {
        match xml.next()? {
            Token::Start(tag) if tag.name() == "workbookPr" => {
                workbook.date_1904 = attribute(&tag, "date1904")?.is_some_and(|on| on == "1" || on == "true");
            }
            Token::Start(tag) if tag.name() == "sheet" => {
                let (mut name, mut relation, mut id) = (None, None, None);
                for attribute in tag.attributes() {
                    let (key, value) = attribute?;
                    match key {
                        "name" => name = Some(value.into_owned()),
                        "sheetId" => id = Some(value.into_owned()),
                        // `r:id`, whatever prefix the relationship namespace has.
                        _ if key.ends_with(":id") => relation = Some(value.into_owned()),
                        _ => {}
                    }
                }
                let (Some(name), Some(relation)) = (name, relation) else {
                    return Err(Error::invalid_input("Invalid sheet entry in workbook.xml"));
                };
                workbook.sheets.push(Sheet { name, relation, id });
            }
            Token::End(tag) if tag.name() == "sheets" => return Ok(workbook),
            Token::Done => return Ok(workbook),
            _ => {}
        }
    }
}

/// A relationship of `xl/_rels/workbook.xml.rels`.
#[derive(Debug)]
pub(super) struct Relation {
    pub(super) id: String,
    pub(super) kind: String,
    pub(super) target: String,
}

impl Relation {
    pub(super) fn is_worksheet(&self) -> bool {
        self.kind.ends_with("/worksheet")
    }

    /// The entry the relationship leads to.
    pub(super) fn path(&self) -> String {
        self.target
            .strip_prefix('/')
            .map_or_else(|| format!("xl/{}", self.target), str::to_owned)
    }
}

/// Reads `xl/_rels/workbook.xml.rels`.
pub(super) fn relations(xml: &mut Xml<impl std::io::BufRead>) -> Result<Vec<Relation>> {
    let mut relations = Vec::new();
    loop {
        match xml.next()? {
            Token::Start(tag) if tag.name() == "Relationship" => {
                let (Some(id), Some(kind), Some(target)) = (
                    attribute(&tag, "Id")?,
                    attribute(&tag, "Type")?,
                    attribute(&tag, "Target")?,
                ) else {
                    return Err(Error::invalid_input("Invalid relationship entry in _rels/.rels"));
                };
                relations.push(Relation { id, kind, target });
            }
            Token::Done => return Ok(relations),
            _ => {}
        }
    }
}

/// The number formats and cell formats of `xl/styles.xml`.
#[derive(Debug, Default)]
pub(super) struct Styles {
    /// `numFmts`: the custom formats by identifier.
    pub(super) number_formats: Vec<(u64, String)>,
    /// `cellXfs`: the number format of each cell style.
    pub(super) cell_formats: Vec<u64>,
}

/// Reads `xl/styles.xml`.
pub(super) fn styles(xml: &mut Xml<impl std::io::BufRead>) -> Result<Styles> {
    let mut styles = Styles::default();
    // Differential formats have number formats of their own outside of `numFmts`.
    let mut in_number_formats = false;
    let mut in_cell_formats = false;
    loop {
        match xml.next()? {
            Token::Start(tag) => match tag.name() {
                "numFmts" => in_number_formats = true,
                "cellXfs" => in_cell_formats = true,
                "numFmt" if in_number_formats => {
                    let id = attribute(&tag, "numFmtId")?
                        .ok_or_else(|| Error::invalid_input("Invalid numFmt entry in styles.xml"))?;
                    let code = attribute(&tag, "formatCode")?.unwrap_or_default();
                    styles.number_formats.push((leading_number(&id), code));
                }
                "xf" if in_cell_formats => {
                    let id = attribute(&tag, "numFmtId")?
                        .ok_or_else(|| Error::invalid_input("Invalid xf entry in styles.xml"))?;
                    styles.cell_formats.push(leading_number(&id));
                }
                _ => {}
            },
            Token::End(tag) => match tag.name() {
                "numFmts" => in_number_formats = false,
                "cellXfs" => in_cell_formats = false,
                _ => {}
            },
            Token::Done => return Ok(styles),
            _ => {}
        }
    }
}

/// `strtol` for the nonnegative numbers of a workbook.
pub(super) fn leading_number(text: &str) -> u64 {
    text.bytes()
        .take_while(u8::is_ascii_digit)
        .fold(0, |number: u64, digit| {
            number.saturating_mul(10).saturating_add(u64::from(digit - b'0'))
        })
}
