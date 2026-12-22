//! XML documents of the services: a small tree to read, and a writer for request bodies.

use std::fmt::Write as _;

use quick_xml::Reader;
use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::Event;

/// Deeper documents than any service sends are refused.
const MAX_DEPTH: usize = 64;

#[derive(Clone, Debug, Default)]
pub(super) struct Element {
    pub(super) name: String,
    /// The text of an element without children.
    text: String,
    children: Vec<Element>,
}

impl Element {
    pub(super) fn child(&self, name: &str) -> Option<&Self> {
        self.children.iter().find(|child| child.name == name)
    }

    /// The elements `item` in the element `list`.
    pub(super) fn items<'a>(&'a self, list: &str, item: &'a str) -> impl Iterator<Item = &'a Self> + 'a {
        self.child(list).into_iter().flat_map(move |list| list.all(item))
    }

    pub(super) fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Self> + 'a {
        self.children.iter().filter(move |child| child.name == name)
    }

    /// The text of a child; empty if there is none.
    pub(super) fn text(&self, name: &str) -> &str {
        self.child(name).map_or("", |child| &child.text)
    }

    /// The text of a child, or `None` if it is missing.
    pub(super) fn optional_text(&self, name: &str) -> Option<&str> {
        self.child(name).map(|child| child.text.as_str())
    }

    pub(super) fn own_text(&self) -> &str {
        &self.text
    }

    pub(super) fn flag(&self, name: &str) -> bool {
        let text = self.text(name).trim();
        text == "1" || text.eq_ignore_ascii_case("true")
    }
}

pub(super) fn parse(document: &[u8]) -> Result<Element, String> {
    let malformed = || "XML_ERROR_PARSING".to_owned();
    let document = std::str::from_utf8(document).map_err(|_| malformed())?;
    let mut reader = Reader::from_str(document);
    // The document itself is the element at the bottom.
    let mut open = vec![Element::default()];
    let append = |open: &mut Vec<Element>, text: &str| {
        if let Some(element) = open.last_mut() {
            element.text.push_str(text);
        }
    };
    loop {
        match reader.read_event().map_err(|_| malformed())? {
            Event::Start(tag) => {
                if open.len() > MAX_DEPTH {
                    return Err(malformed());
                }
                open.push(Element {
                    name: tag.local_name().as_ref().to_owned(),
                    ..Element::default()
                });
            }
            Event::Empty(tag) => {
                let element = Element {
                    name: tag.local_name().as_ref().to_owned(),
                    ..Element::default()
                };
                open.last_mut().ok_or_else(malformed)?.children.push(element);
            }
            Event::End(_) => {
                let mut element = open.pop().ok_or_else(malformed)?;
                if !element.children.is_empty() {
                    // Only the layout of the document.
                    element.text = String::new();
                }
                open.last_mut().ok_or_else(malformed)?.children.push(element);
            }
            Event::Text(text) => append(&mut open, &text),
            Event::CData(text) => append(&mut open, &text),
            Event::GeneralRef(reference) => {
                if let Some(character) = reference.resolve_char_ref().map_err(|_| malformed())? {
                    append(&mut open, character.encode_utf8(&mut [0; 4]));
                } else {
                    append(&mut open, resolve_xml_entity(&reference).ok_or_else(malformed)?);
                }
            }
            Event::Eof => break,
            Event::Decl(_) | Event::PI(_) | Event::Comment(_) | Event::DocType(_) => {}
        }
    }
    let mut document = open.pop().ok_or_else(malformed)?;
    if !open.is_empty() || document.children.len() != 1 {
        return Err(malformed());
    }
    document.children.pop().ok_or_else(malformed)
}

/// Writes the body of a request to S3.
pub(super) struct Writer {
    out: String,
    open: Vec<&'static str>,
}

impl Writer {
    pub(super) fn new(root: &'static str) -> Self {
        Self {
            out: format!(
                "<?xml version=\"1.0\"?>\n<{root} xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\n"
            ),
            open: vec![root],
        }
    }

    fn indent(&mut self) {
        for _ in 0..self.open.len() {
            self.out.push_str("    ");
        }
    }

    pub(super) fn element(&mut self, name: &'static str, write: impl FnOnce(&mut Self)) {
        self.indent();
        let _ = writeln!(self.out, "<{name}>");
        self.open.push(name);
        write(self);
        self.open.pop();
        self.indent();
        let _ = writeln!(self.out, "</{name}>");
    }

    pub(super) fn text(&mut self, name: &'static str, text: &str) {
        self.indent();
        let _ = write!(self.out, "<{name}>");
        for character in text.chars() {
            match character {
                '&' => self.out.push_str("&amp;"),
                '<' => self.out.push_str("&lt;"),
                '>' => self.out.push_str("&gt;"),
                // A parser would read a plain one as a line feed.
                '\r' => self.out.push_str("&#xD;"),
                other => self.out.push(other),
            }
        }
        let _ = writeln!(self.out, "</{name}>");
    }

    pub(super) fn finish(mut self) -> Vec<u8> {
        for name in self.open.drain(..).rev() {
            let _ = writeln!(self.out, "</{name}>");
        }
        self.out.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::{Writer, parse};

    #[test]
    fn keeps_the_text_of_leaves_and_drops_the_layout() {
        let document = parse(
            b"<?xml version=\"1.0\"?>\n<a xmlns=\"x\">\n  <k> a&amp;b&#x41; </k>\n  <l><m>1</m>\n<m/></l>\n</a>\n",
        )
        .unwrap();
        assert_eq!(document.name, "a");
        assert_eq!(document.text("k"), " a&bA ");
        assert_eq!(document.own_text(), "");
        let items: Vec<_> = document.items("l", "m").map(super::Element::own_text).collect();
        assert_eq!(items, ["1", ""]);
        assert_eq!(document.optional_text("n"), None);
    }

    #[test]
    fn refuses_what_is_no_document() {
        for text in ["", "x", "<a>", "<a></b>", "<a/><b/>", "<a>&nope;</a>"] {
            assert!(parse(text.as_bytes()).is_err(), "{text}");
        }
        assert!(parse("<a>".repeat(10_000).as_bytes()).is_err());
    }

    #[test]
    fn writes_what_the_sdk_writes() {
        let mut writer = Writer::new("Tagging");
        writer.element("TagSet", |set| {
            set.element("Tag", |tag| {
                tag.text("Key", "a");
                tag.text("Value", "x<y&\"z");
            });
        });
        assert_eq!(
            String::from_utf8(writer.finish()).unwrap(),
            "<?xml version=\"1.0\"?>\n<Tagging xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\n    <TagSet>\n        <Tag>\n            <Key>a</Key>\n            <Value>x&lt;y&amp;\"z</Value>\n        </Tag>\n    </TagSet>\n</Tagging>\n"
        );
    }
}
