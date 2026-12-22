//! The XML documents of S3 (`S3XMLReader` and `S3XMLWriter`): a strict reader for the ones a
//! server answers with, and the bodies of the requests that have one.
use std::borrow::Cow;

/// A failed request. Fields the server left out are empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Failure {
    pub code: String,
    pub message: String,
    pub access_key_id: String,
    pub region: String,
}

/// The answer to a request of a multipart upload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Reply {
    Initialized {
        upload_id: String,
    },
    Completed,
    Failed(Failure),
    /// A document that is none of these.
    Other,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Object {
    pub key: String,
    pub last_modified: String,
    pub etag: String,
    pub size: String,
}

/// A page of `ListObjectsV2`. Keys and prefixes are as the server encoded them.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Listing {
    pub objects: Vec<Object>,
    pub prefixes: Vec<String>,
    pub continuation: String,
}

/// A key that a bulk delete could not remove.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Undeleted {
    pub key: String,
    pub code: String,
    pub message: String,
}

/// `None` when `text` is no well-formed document.
pub(crate) fn parse_reply(text: &[u8]) -> Option<Reply> {
    let root = parse(text)?;
    Some(match root.name {
        "InitiateMultipartUploadResult" => match root.child_text("UploadId") {
            Some(Some(id)) if !id.is_empty() => Reply::Initialized {
                upload_id: id.to_owned(),
            },
            _ => Reply::Other,
        },
        "CompleteMultipartUploadResult" => match root.child_text("ETag") {
            Some(Some(etag)) if !etag.is_empty() => Reply::Completed,
            _ => Reply::Other,
        },
        "Error" => {
            let text = |name| root.child_text(name).flatten().unwrap_or_default().to_owned();
            Reply::Failed(Failure {
                code: text("Code"),
                message: text("Message"),
                access_key_id: text("AWSAccessKeyId"),
                region: text("Region"),
            })
        }
        _ => Reply::Other,
    })
}

pub(crate) fn parse_failure(text: &[u8]) -> Option<Failure> {
    match parse_reply(text)? {
        Reply::Failed(failure) => Some(failure),
        _ => None,
    }
}

pub(crate) fn parse_listing(text: &[u8]) -> Option<Listing> {
    let root = parse(text).filter(|root| root.name == "ListBucketResult")?;
    let mut listing = Listing {
        continuation: root
            .child_text("NextContinuationToken")?
            .unwrap_or_default()
            .to_owned(),
        ..Listing::default()
    };
    for child in root.own_children() {
        let text = |name| {
            child
                .child_text(name)
                .map(|text| text.unwrap_or_default().to_owned())
        };
        match child.name {
            "Contents" => listing.objects.push(Object {
                key: text("Key").filter(|key| !key.is_empty())?,
                last_modified: text("LastModified")?,
                etag: text("ETag")?,
                size: text("Size")?,
            }),
            "CommonPrefixes" => {
                let prefix = text("Prefix")?;
                if !prefix.is_empty() {
                    listing.prefixes.push(prefix);
                }
            }
            _ => {}
        }
    }
    Some(listing)
}

pub(crate) fn parse_deletion(text: &[u8]) -> Option<Vec<Undeleted>> {
    let root = parse(text).filter(|root| root.name == "DeleteResult")?;
    root.own_children()
        .filter(|child| child.name == "Error")
        .map(|child| {
            let text = |name| {
                child
                    .child_text(name)
                    .map(|text| text.unwrap_or_default().to_owned())
            };
            Some(Undeleted {
                key: text("Key").filter(|key| !key.is_empty())?,
                code: text("Code").filter(|code| !code.is_empty())?,
                message: text("Message")?,
            })
        })
        .collect()
}

fn escape(text: &str, result: &mut String) {
    for character in text.chars() {
        match character {
            '&' => result.push_str("&amp;"),
            '<' => result.push_str("&lt;"),
            '>' => result.push_str("&gt;"),
            '\r' => result.push_str("&#13;"),
            _ => result.push(character),
        }
    }
}

pub(crate) fn delete_request<'a>(keys: impl IntoIterator<Item = &'a str>) -> String {
    let mut result = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Delete xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">",
    );
    for key in keys {
        result.push_str("<Object><Key>");
        escape(key, &mut result);
        result.push_str("</Key></Object>");
    }
    result.push_str("<Quiet>true</Quiet></Delete>");
    result
}

pub(crate) fn completion_request<'a>(etags: impl IntoIterator<Item = &'a str>) -> String {
    let mut result =
        String::from("<CompleteMultipartUpload xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">");
    for (index, etag) in etags.into_iter().enumerate() {
        result.push_str("<Part><ETag>");
        escape(etag, &mut result);
        result.push_str("</ETag><PartNumber>");
        result.push_str(&(index + 1).to_string());
        result.push_str("</PartNumber></Part>");
    }
    result.push_str("</CompleteMultipartUpload>");
    result
}

#[derive(Debug)]
struct Node<'a> {
    name: &'a str,
    namespace: Cow<'a, str>,
    text: String,
    children: Vec<Self>,
}

impl<'a> Node<'a> {
    /// The children in the namespace of this node.
    fn own_children(&self) -> impl Iterator<Item = &Self> {
        self.children
            .iter()
            .filter(|child| child.namespace == self.namespace)
    }

    /// The text of the only child called `name`, if there is one. `None` when there are
    /// several, or it is no plain text.
    #[allow(clippy::option_option, reason = "a missing child and a wrong one differ")]
    fn child_text(&self, name: &str) -> Option<Option<&str>> {
        let mut matches = self.own_children().filter(|child| child.name == name);
        let Some(child) = matches.next() else {
            return Some(None);
        };
        (matches.next().is_none() && child.children.is_empty()).then_some(Some(child.text.as_str()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Name<'a> {
    prefix: &'a str,
    local: &'a str,
}

struct Open<'a> {
    name: Name<'a>,
    node: Node<'a>,
    /// How many namespaces were declared outside this element.
    outer_namespaces: usize,
}

struct Reader<'a> {
    rest: &'a str,
    root: Option<Node<'a>>,
    open: Vec<Open<'a>>,
    /// Prefixes and their namespaces, innermost last.
    namespaces: Vec<(&'a str, Cow<'a, str>)>,
}

const XML_NAMESPACE: &str = "http://www.w3.org/XML/1998/namespace";
const XMLNS_NAMESPACE: &str = "http://www.w3.org/2000/xmlns/";
const MOST_NESTED: usize = 256;

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

fn is_name_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"_.-".contains(&byte)
}

fn is_character(character: char) -> bool {
    matches!(character, '\t' | '\n' | '\r' | ' '..='\u{FFFD}' | '\u{10000}'..)
}

fn parse(text: &[u8]) -> Option<Node<'_>> {
    let text = std::str::from_utf8(text).ok()?;
    if !text.chars().all(is_character) {
        return None;
    }
    let mut reader = Reader {
        rest: text.strip_prefix('\u{FEFF}').unwrap_or(text),
        root: None,
        open: Vec::new(),
        namespaces: vec![("xml", Cow::Borrowed(XML_NAMESPACE))],
    };
    reader.document()?;
    reader.root.filter(|_| reader.open.is_empty())
}

impl<'a> Reader<'a> {
    /// Skips `token` if it comes next.
    fn accept(&mut self, token: &str) -> bool {
        let rest = self.rest.strip_prefix(token);
        self.rest = rest.unwrap_or(self.rest);
        rest.is_some()
    }

    fn expect(&mut self, token: &str) -> Option<()> {
        self.accept(token).then_some(())
    }

    /// The text before `token`, which is skipped too.
    fn until(&mut self, token: &str) -> Option<&'a str> {
        let (text, rest) = self.rest.split_once(token)?;
        self.rest = rest;
        Some(text)
    }

    fn take_while(&mut self, accepts: impl Fn(u8) -> bool) -> &'a str {
        let end = self.rest.bytes().position(|byte| !accepts(byte));
        let (text, rest) = self.rest.split_at(end.unwrap_or(self.rest.len()));
        self.rest = rest;
        text
    }

    /// Skips white space and tells whether there was any.
    fn space(&mut self) -> bool {
        !self.take_while(is_space).is_empty()
    }

    fn document(&mut self) -> Option<()> {
        if self.accept("<?xml") {
            self.declaration()?;
        }
        while !self.rest.is_empty() {
            if !self.rest.starts_with('<') {
                self.text()?;
            } else if self.accept("<!--") {
                let comment = self.until("-->")?;
                // `--` ends a comment and nothing else.
                if comment.contains("--") || comment.ends_with('-') {
                    return None;
                }
            } else if self.accept("<![CDATA[") {
                let text = self.until("]]>")?;
                self.open.last_mut()?.node.text.push_str(text);
            } else if self.accept("</") {
                let name = self.name()?;
                self.space();
                self.expect(">")?;
                self.close(name)?;
            } else {
                // Neither document types nor processing instructions start with a name.
                self.accept("<");
                self.element()?;
            }
        }
        Some(())
    }

    fn declaration(&mut self) -> Option<()> {
        let mut attributes = Vec::new();
        let mut spaced = self.space();
        while !self.accept("?>") {
            if !spaced {
                return None;
            }
            let name = self.name().filter(|name| name.prefix.is_empty())?;
            self.equals()?;
            let quote = self.quote()?;
            let value = self.take_while(is_name_byte);
            self.expect(quote)?;
            attributes.push((name.local, value));
            spaced = self.space();
        }
        let mut attributes = attributes.into_iter().peekable();
        if attributes.next() != Some(("version", "1.0")) {
            return None;
        }
        if let Some((_, encoding)) = attributes.next_if(|(name, _)| *name == "encoding")
            && !encoding.eq_ignore_ascii_case("utf-8")
        {
            return None;
        }
        if let Some((_, standalone)) = attributes.next_if(|(name, _)| *name == "standalone")
            && !matches!(standalone, "yes" | "no")
        {
            return None;
        }
        attributes.next().is_none().then_some(())
    }

    fn name(&mut self) -> Option<Name<'a>> {
        let first = self.name_part()?;
        if !self.accept(":") {
            return Some(Name {
                prefix: "",
                local: first,
            });
        }
        let local = self.name_part()?;
        (!self.rest.starts_with(':')).then_some(Name { prefix: first, local })
    }

    fn name_part(&mut self) -> Option<&'a str> {
        let start = *self.rest.as_bytes().first()?;
        is_name_start(start).then(|| self.take_while(is_name_byte))
    }

    fn equals(&mut self) -> Option<()> {
        self.space();
        self.expect("=")?;
        self.space();
        Some(())
    }

    fn quote(&mut self) -> Option<&'static str> {
        ["\"", "'"].into_iter().find(|quote| self.accept(quote))
    }

    fn text(&mut self) -> Option<()> {
        let end = self.rest.find('<').unwrap_or(self.rest.len());
        let (text, rest) = self.rest.split_at(end);
        self.rest = rest;
        let Some(element) = self.open.last_mut() else {
            return text.bytes().all(is_space).then_some(());
        };
        if text.contains("]]>") {
            return None;
        }
        resolve(text, |piece| element.node.text.push_str(piece))
    }

    fn element(&mut self) -> Option<()> {
        if self.root.is_some() || self.open.len() >= MOST_NESTED {
            return None;
        }
        let name = self.name()?;
        let mut attributes: Vec<(Name<'a>, String)> = Vec::new();
        let empty = loop {
            let spaced = self.space();
            if self.accept(">") {
                break false;
            }
            if self.accept("/>") {
                break true;
            }
            if !spaced {
                return None;
            }
            let attribute = self.name()?;
            if attributes.iter().any(|(known, _)| *known == attribute) {
                return None;
            }
            self.equals()?;
            let quote = self.quote()?;
            let text = self.until(quote).filter(|text| !text.contains('<'))?;
            let mut value = String::with_capacity(text.len());
            resolve(text, |piece| value.push_str(piece))?;
            attributes.push((attribute, value));
        };
        let outer_namespaces = self.namespaces.len();
        self.declare_namespaces(&attributes)?;
        self.check_attributes(&attributes)?;
        let namespace = self.namespace(name)?;
        self.open.push(Open {
            name,
            node: Node {
                name: name.local,
                namespace,
                text: String::new(),
                children: Vec::new(),
            },
            outer_namespaces,
        });
        if empty { self.close(name) } else { Some(()) }
    }

    fn close(&mut self, name: Name<'_>) -> Option<()> {
        let element = self.open.pop().filter(|element| element.name == name)?;
        self.namespaces.truncate(element.outer_namespaces);
        match self.open.last_mut() {
            Some(parent) => parent.node.children.push(element.node),
            None => self.root = Some(element.node),
        }
        Some(())
    }

    fn declare_namespaces(&mut self, attributes: &[(Name<'a>, String)]) -> Option<()> {
        for (name, value) in attributes {
            let prefix = match (name.prefix, name.local) {
                ("", "xmlns") => "",
                ("xmlns", prefix) => prefix,
                _ => continue,
            };
            let reserved = prefix == "xmlns" || value == XMLNS_NAMESPACE;
            let misnamed = (prefix == "xml") != (value == XML_NAMESPACE);
            if reserved || misnamed || !prefix.is_empty() && value.is_empty() {
                return None;
            }
            self.namespaces.push((prefix, Cow::Owned(value.clone())));
        }
        Some(())
    }

    fn namespace(&self, name: Name<'_>) -> Option<Cow<'a, str>> {
        let binding = self
            .namespaces
            .iter()
            .rev()
            .find(|(prefix, _)| *prefix == name.prefix);
        match binding {
            Some((_, namespace)) => Some(namespace.clone()),
            None => name.prefix.is_empty().then_some(Cow::Borrowed("")),
        }
    }

    /// Two attributes with different prefixes may still have the same name.
    fn check_attributes(&self, attributes: &[(Name<'a>, String)]) -> Option<()> {
        let mut known = Vec::new();
        for (name, _) in attributes {
            if name.prefix.is_empty() || name.prefix == "xmlns" {
                continue;
            }
            let expanded = (self.namespace(*name)?, name.local);
            if known.contains(&expanded) {
                return None;
            }
            known.push(expanded);
        }
        Some(())
    }
}

/// Hands over `text` piece by piece, with its references replaced by what they stand for.
fn resolve(mut text: &str, mut push: impl FnMut(&str)) -> Option<()> {
    while let Some((plain, rest)) = text.split_once('&') {
        push(plain);
        let (reference, rest) = rest.split_once(';')?;
        text = rest;
        let character = match reference {
            "lt" => '<',
            "gt" => '>',
            "amp" => '&',
            "apos" => '\'',
            "quot" => '"',
            _ => {
                let number = reference.strip_prefix('#')?;
                let (digits, base) = number
                    .strip_prefix('x')
                    .map_or((number, 10), |digits| (digits, 16));
                if !digits.bytes().all(|digit| char::from(digit).is_digit(base)) {
                    return None;
                }
                char::from_u32(u32::from_str_radix(digits, base).ok()?).filter(|c| is_character(*c))?
            }
        };
        push(character.encode_utf8(&mut [0; 4]));
    }
    push(text);
    Some(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn listings_are_read_with_their_namespace() {
        let text = concat!(
            "\u{FEFF}<?xml version=\"1.0\" encoding=\"UTF-8\" standalone='yes' ?>\n<!-- a - b -->",
            "<ListBucketResult xmlns=\"s3\" xmlns:o='other'>",
            "<o:NextContinuationToken>no</o:NextContinuationToken>",
            "<NextContinuationToken>1&amp;2</NextContinuationToken>",
            "<Contents><Key>a%20b</Key><Size>7</Size><ETag>&quot;x&#34;</ETag></Contents>",
            "<Contents><Key><![CDATA[<c>]]></Key><o:Size>9</o:Size></Contents>",
            "<CommonPrefixes><Prefix>dir/</Prefix></CommonPrefixes><CommonPrefixes/>",
            "</ListBucketResult >\n",
        );
        let listing = parse_listing(text.as_bytes()).unwrap();
        assert_eq!(listing.continuation, "1&2");
        assert_eq!(listing.prefixes, ["dir/"]);
        let object = |key: &str, size: &str, etag: &str| Object {
            key: key.into(),
            size: size.into(),
            etag: etag.into(),
            ..Object::default()
        };
        assert_eq!(
            listing.objects,
            [object("a%20b", "7", "\"x\""), object("<c>", "", "")]
        );
    }

    #[test]
    fn replies_are_told_apart() {
        let reply = |text: &str| parse_reply(text.as_bytes());
        let upload = "<InitiateMultipartUploadResult><UploadId>7</UploadId></InitiateMultipartUploadResult>";
        assert_eq!(
            reply(upload),
            Some(Reply::Initialized {
                upload_id: "7".into()
            })
        );
        let done = "<CompleteMultipartUploadResult><ETag>e</ETag></CompleteMultipartUploadResult>";
        assert_eq!(reply(done), Some(Reply::Completed));
        assert_eq!(reply("<CompleteMultipartUploadResult/>"), Some(Reply::Other));
        let failure = parse_failure(b"<Error><Code>SlowDown</Code><Code>x</Code><Region>eu</Region></Error>");
        let expected = Failure {
            region: "eu".into(),
            ..Failure::default()
        };
        assert_eq!(failure, Some(expected), "a repeated field counts as missing");
        assert_eq!(parse_failure(b"<html></html>"), None);
        let errors =
            parse_deletion(b"<DeleteResult><Error><Key>k</Key><Code>c</Code></Error></DeleteResult>");
        let (key, code) = ("k".to_owned(), "c".to_owned());
        assert_eq!(
            errors,
            Some(vec![Undeleted {
                key,
                code,
                message: String::new()
            }])
        );
        assert_eq!(
            parse_deletion(b"<DeleteResult><Error><Key>k</Key></Error></DeleteResult>"),
            None
        );
    }

    #[test]
    fn malformed_documents_are_refused() {
        for text in [
            "",
            "text",
            "<a>",
            "<a></b>",
            "<a/><b/>",
            "<a>&unknown;</a>",
            "<a>&#0;</a>",
            "<a>&#+65;</a>",
            "<a>&#x;</a>",
            "<a>]]></a>",
            "<a x='1' x='2'/>",
            "<a x='1'y='2'/>",
            "<a x='<'/>",
            "<p:a/>",
            "<a xmlns:p=''/>",
            "<a xmlns:p='u' xmlns:q='u' p:x='1' q:x='2'/>",
            "<!DOCTYPE a><a/>",
            "<?pi?><a/>",
            " <?xml version='1.0'?><a/>",
            "<?xml version='1.1'?><a/>",
            "<?xml version='1.0' encoding='latin1'?><a/>",
            "<!-- -- --><a/>",
            "<!-- ---><a/>",
            "<a>\u{1}</a>",
        ] {
            assert!(parse(text.as_bytes()).is_none(), "{text}");
        }
        assert!(parse(b"<a>\xff</a>").is_none());
        let nested = |depth: usize| format!("{}{}", "<a>".repeat(depth), "</a>".repeat(depth));
        assert!(parse(nested(256).as_bytes()).is_some());
        assert!(parse(nested(257).as_bytes()).is_none());
    }

    #[test]
    fn requests_escape_keys() {
        assert_eq!(
            delete_request(["a&b", "<\r>"]),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Delete xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Object><Key>a&amp;b</Key></Object><Object><Key>&lt;&#13;&gt;</Key></Object><Quiet>true</Quiet></Delete>"
        );
        assert!(completion_request(["\"1\"", "2"]).contains(
            "<Part><ETag>\"1\"</ETag><PartNumber>1</PartNumber></Part><Part><ETag>2</ETag><PartNumber>2</PartNumber></Part>"
        ));
    }
}
