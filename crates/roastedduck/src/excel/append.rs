//! `COPY ... TO` with `MODE 'append'` or `'replace'`: a workbook with one more or one other
//! sheet. All else is copied as it is, without compressing it again.

use std::collections::HashSet;

use roastedduck_common::{Error, ErrorKind, Result, byte_format};

use super::package::{Package, Relation, Sheet, Styles, leading_number, zip_error};
use super::write::{Archive, NUMBER_FORMATS, escape, write_entry};
use super::xml::Xml;
use super::{error, package};

const CONTENT_TYPES: &str = "[Content_Types].xml";
const WORKBOOK: &str = "xl/workbook.xml";
const RELATIONS: &str = "xl/_rels/workbook.xml.rels";
const STYLES: &str = "xl/styles.xml";
const SHEETS: &str = "xl/worksheets/";

/// What a sheet written into an existing workbook needs of it.
pub(super) struct ExistingWorkbook {
    /// The entry to write the sheet to.
    pub(super) sheet_entry: String,
    /// The cell style of each `Style`.
    pub(super) styles: [usize; NUMBER_FORMATS.len()],
    /// The entries that change, with their new contents.
    changed_entries: Vec<(&'static str, String)>,
}

impl ExistingWorkbook {
    /// Finds the place of the sheet `name` in the workbook at `path`.
    pub(super) fn new(package: &mut Package, path: &[u8], name: &str, replace: bool) -> Result<Self> {
        let content_types = package.text(CONTENT_TYPES)?;
        let workbook_xml = package.text(WORKBOOK)?;
        let relations_xml = package.text(RELATIONS)?;
        let styles_xml = package.text(STYLES)?;
        let sheets = package::workbook(&mut Xml::new(workbook_xml.as_bytes()))?.sheets;
        let relations = package::relations(&mut Xml::new(relations_xml.as_bytes()))?;
        let styles = ResolvedStyles::new(package::styles(&mut Xml::new(styles_xml.as_bytes()))?);

        let sheet = sheets.iter().find(|sheet| sheet.name.eq_ignore_ascii_case(name));
        let invalid = |message| Error::new_bytes(ErrorKind::InvalidInput, message);
        let mut changed_entries = Vec::new();
        let sheet_entry = match sheet {
            Some(sheet) if replace => replaced_entry(sheet, &relations, name)?,
            None if replace => {
                return Err(invalid(byte_format!(
                    "Sheet '{name}' not found in '{path}' (REPLACE)"
                )));
            }
            Some(_) => {
                return Err(invalid(byte_format!(
                    "Sheet '{name}' already exists in '{path}' (use REPLACE to overwrite)"
                )));
            }
            None => {
                let file = unused_file_name(&relations);
                let sheet_id = 1 + sheets
                    .iter()
                    .filter_map(|sheet| sheet.id.as_deref())
                    .map(leading_number)
                    .max()
                    .unwrap_or(0);
                let relation_id = 1 + relations.iter().map(relation_number).max().unwrap_or(0);
                changed_entries.push((
                    CONTENT_TYPES,
                    insert_before(
                        &content_types,
                        "</Types>",
                        CONTENT_TYPES,
                        &format!(
                            r#"<Override PartName="/xl/worksheets/{file}" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>"#
                        ),
                    )?,
                ));
                changed_entries.push((
                    WORKBOOK,
                    insert_before(
                        &workbook_xml,
                        "</sheets>",
                        WORKBOOK,
                        &format!(
                            r#"<sheet name="{}" state="visible" sheetId="{sheet_id}" r:id="rId{relation_id}"/>"#,
                            escape(name)
                        ),
                    )?,
                ));
                changed_entries.push((
                    RELATIONS,
                    insert_before(
                        &relations_xml,
                        "</Relationships>",
                        RELATIONS,
                        &format!(
                            r#"<Relationship Id="rId{relation_id}" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/{file}"/>"#
                        ),
                    )?,
                ));
                format!("{SHEETS}{file}")
            }
        };
        if styles.has_additions() {
            changed_entries.push((STYLES, styles.add_to(styles_xml)?));
        }
        Ok(Self {
            sheet_entry,
            styles: styles.cell_styles,
            changed_entries,
        })
    }

    /// Writes all entries but that of the sheet.
    pub(super) fn copy(&self, package: &mut Package, archive: &mut Archive) -> Result<()> {
        for (name, contents) in &self.changed_entries {
            write_entry(archive, name, contents)?;
        }
        let rewritten: HashSet<&[u8]> = self
            .changed_entries
            .iter()
            .map(|(name, _)| name.as_bytes())
            .chain([self.sheet_entry.as_bytes()])
            .collect();
        let source = package.archive();
        for index in 0..source.len() {
            let entry = source.by_index_raw(index).map_err(zip_error)?;
            if !entry.is_dir() && !rewritten.contains(entry.name_raw()) {
                archive.raw_copy_file(entry).map_err(zip_error)?;
            }
        }
        Ok(())
    }
}

/// The entry of `sheet`, which keeps its name so that all references to it stay valid.
fn replaced_entry(sheet: &Sheet, relations: &[Relation], name: &str) -> Result<String> {
    let relation = relations
        .iter()
        .find(|relation| relation.id == sheet.relation)
        .ok_or_else(|| {
            error(format!(
                "Could not resolve relationship '{}' for sheet '{name}'",
                sheet.relation
            ))
        })?;
    let path = relation.path();
    if path.strip_prefix(SHEETS).is_none_or(|file| file.contains('/')) {
        return Err(error(format!(
            "REPLACE not supported: sheet '{name}' is stored at '{path}', expected {SHEETS}<name>"
        )));
    }
    Ok(path)
}

/// The number of an identifier such as `rId3`.
fn relation_number(relation: &Relation) -> u64 {
    relation
        .id
        .strip_prefix("rId")
        .filter(|number| number.bytes().all(|byte| byte.is_ascii_digit()))
        .map_or(0, leading_number)
}

/// The first of `sheet1.xml`, `sheet2.xml`, ... that no worksheet has.
fn unused_file_name(relations: &[Relation]) -> String {
    let used: HashSet<u64> = relations
        .iter()
        .filter(|relation| relation.is_worksheet())
        .filter_map(|relation| {
            let file = relation.target.rsplit('/').next()?;
            let number = file.strip_prefix("sheet")?.strip_suffix(".xml")?;
            (!number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| leading_number(number))
        })
        .collect();
    let mut number = 1;
    while used.contains(&number) {
        number += 1;
    }
    format!("sheet{number}.xml")
}

/// Inserts `addition` before the last `tag` of `xml`, the contents of `entry`.
fn insert_before(xml: &str, tag: &str, entry: &str, addition: &str) -> Result<String> {
    let position = xml.rfind(tag).ok_or_else(|| {
        let entry = entry
            .rsplit('/')
            .next()
            .filter(|_| entry == STYLES)
            .unwrap_or(entry);
        error(format!("Cannot patch {entry}: missing {tag}"))
    })?;
    let mut result = xml.to_owned();
    result.insert_str(position, addition);
    Ok(result)
}

/// The cell styles of a workbook, with those added that it lacks (`ResolveStyles`).
#[derive(Default)]
struct ResolvedStyles {
    cell_styles: [usize; NUMBER_FORMATS.len()],
    number_formats: Styles,
    /// The `numFmt` and `xf` elements to add.
    new_number_formats: Vec<String>,
    new_cell_formats: Vec<String>,
}

impl ResolvedStyles {
    fn new(styles: Styles) -> Self {
        let mut resolved = Self {
            number_formats: styles,
            ..Self::default()
        };
        let Styles {
            number_formats,
            cell_formats,
        } = &mut resolved.number_formats;
        let mut next_id = number_formats.iter().map(|(id, _)| id + 1).fold(165, u64::max);
        for (code, style) in NUMBER_FORMATS.into_iter().zip(&mut resolved.cell_styles) {
            let found = number_formats.iter().find(|(_, format)| format == code);
            let id = if let Some((id, _)) = found {
                *id
            } else {
                resolved.new_number_formats.push(format!(
                    r#"<numFmt formatCode="{}" numFmtId="{next_id}"/>"#,
                    escape(code)
                ));
                number_formats.push((next_id, code.to_owned()));
                next_id += 1;
                next_id - 1
            };
            *style = cell_formats
                .iter()
                .position(|format| *format == id)
                .unwrap_or_else(|| {
                    resolved
                        .new_cell_formats
                        .push(format!(r#"<xf numFmtId="{id}" xfId="0"/>"#));
                    cell_formats.push(id);
                    cell_formats.len() - 1
                });
        }
        resolved
    }

    fn has_additions(&self) -> bool {
        !self.new_number_formats.is_empty() || !self.new_cell_formats.is_empty()
    }

    /// Adds the new styles to `xml`, the contents of `xl/styles.xml` (`PatchStylesXml`).
    fn add_to(&self, mut xml: String) -> Result<String> {
        if !self.new_cell_formats.is_empty() {
            xml = insert_before(&xml, "</cellXfs>", STYLES, &self.new_cell_formats.concat())?;
            set_count(&mut xml, "<cellXfs", self.number_formats.cell_formats.len());
        }
        if self.new_number_formats.is_empty() {
            return Ok(xml);
        }
        let additions = self.new_number_formats.concat();
        if xml.contains("</numFmts>") {
            xml = insert_before(&xml, "</numFmts>", STYLES, &additions)?;
            set_count(&mut xml, "<numFmts", self.number_formats.number_formats.len());
            return Ok(xml);
        }
        let start = xml
            .find("<styleSheet")
            .ok_or_else(|| error("Cannot patch styles.xml: missing <styleSheet>"))?;
        let end = xml[start..]
            .find('>')
            .ok_or_else(|| error("Cannot patch styles.xml: malformed <styleSheet>"))?;
        let count = self.new_number_formats.len();
        xml.insert_str(
            start + end + 1,
            &format!(r#"<numFmts count="{count}">{additions}</numFmts>"#),
        );
        Ok(xml)
    }
}

/// Sets the `count` attribute of the first element that starts with `tag`, if it has one.
fn set_count(xml: &mut String, tag: &str, count: usize) {
    const ATTRIBUTE: &str = "count=\"";
    let value = xml.find(tag).and_then(|start| {
        let end = start + xml[start..].find('>')?;
        let value = start + xml[start..end].find(ATTRIBUTE)? + ATTRIBUTE.len();
        Some(value..value + xml[value..].find('"')?)
    });
    if let Some(value) = value {
        xml.replace_range(value, &count.to_string());
    }
}
