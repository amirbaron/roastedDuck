//! Streaming XML input for the parts of a workbook.

use std::borrow::Cow;
use std::io::BufRead;

use quick_xml::events::{BytesEnd, BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use roastedduck_common::{Error, Result};
use roastedduck_function::registered_files::callback_error;

/// A start tag; names come without their namespace prefix.
pub(super) struct Tag<'a>(BytesStart<'a>);

impl Tag<'_> {
    pub(super) fn name(&self) -> &str {
        local_name(self.0.name().0)
    }

    /// The attributes with their prefixes and unescaped values.
    pub(super) fn attributes(&self) -> impl Iterator<Item = Result<(&str, Cow<'_, str>)>> {
        let mut attributes = self.0.attributes();
        attributes.with_checks(false);
        attributes.map(|attribute| {
            let attribute = attribute.map_err(|error| parse_error(&error))?;
            let value = attribute
                .normalized_value(XmlVersion::Implicit1_0)
                .map_err(|error| parse_error(&error))?;
            Ok((attribute.key.0, value))
        })
    }
}

/// An end tag; names come without their namespace prefix.
pub(super) struct EndTag<'a>(BytesEnd<'a>);

impl EndTag<'_> {
    pub(super) fn name(&self) -> &str {
        local_name(self.0.name().0)
    }
}

fn local_name(name: &str) -> &str {
    name.split_once(':').map_or(name, |(_, name)| name)
}

/// The value of the attribute `name` of `tag`.
pub(super) fn attribute(tag: &Tag<'_>, name: &str) -> Result<Option<String>> {
    for attribute in tag.attributes() {
        let (key, value) = attribute?;
        if key == name {
            return Ok(Some(value.into_owned()));
        }
    }
    Ok(None)
}

pub(super) enum Token<'a> {
    Start(Tag<'a>),
    End(EndTag<'a>),
    /// A piece of text; references and CDATA sections come as pieces of their own.
    Text(Cow<'a, str>),
    /// Anything without contents, such as a comment.
    Other,
    /// The document ended.
    Done,
}

pub(super) struct Xml<R> {
    reader: Reader<R>,
    buffer: Vec<u8>,
    depth: usize,
}

impl<R: BufRead> Xml<R> {
    pub(super) fn new(input: R) -> Self {
        let mut reader = Reader::from_reader(input);
        reader.config_mut().expand_empty_elements = true;
        Self {
            reader,
            buffer: Vec::new(),
            depth: 0,
        }
    }

    /// How many bytes were parsed.
    pub(super) fn position(&self) -> u64 {
        self.reader.buffer_position()
    }

    pub(super) fn next(&mut self) -> Result<Token<'_>> {
        self.buffer.clear();
        let event = self
            .reader
            .read_event_into(&mut self.buffer)
            .map_err(|error| match &error {
                quick_xml::Error::Io(cause) => {
                    callback_error(cause).unwrap_or_else(|| super::error(cause.to_string()))
                }
                _ => parse_error(&error),
            })?;
        Ok(match event {
            Event::Start(tag) => {
                self.depth += 1;
                Token::Start(Tag(tag))
            }
            Event::End(tag) => {
                self.depth = self.depth.saturating_sub(1);
                Token::End(EndTag(tag))
            }
            Event::Text(text) => Token::Text(text.xml10_content()),
            Event::CData(text) => Token::Text(text.xml10_content()),
            Event::GeneralRef(reference) => {
                let character = match reference
                    .resolve_char_ref()
                    .map_err(|error| parse_error(&error))?
                {
                    Some(character) => character,
                    None => match &*reference {
                        "lt" => '<',
                        "gt" => '>',
                        "amp" => '&',
                        "quot" => '"',
                        "apos" => '\'',
                        _ => return Err(parse_error("undefined entity")),
                    },
                };
                Token::Text(character.to_string().into())
            }
            Event::Eof if self.depth > 0 => return Err(parse_error("no element found")),
            Event::Eof => Token::Done,
            _ => Token::Other,
        })
    }
}

fn parse_error(error: &(impl std::fmt::Display + ?Sized)) -> Error {
    super::error(format!("XML parse error: {error}"))
}
