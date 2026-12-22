//! Avro schemas: read from JSON as the Avro C library DuckDB uses reads them, and written in
//! the form that library writes.

use std::collections::HashMap;

use roastedduck_common::{Error, Result, stack};
use roastedduck_json::yyjson::{Doc, JsonArena, ValId, tag};

/// Deeper schemas are rejected instead of being turned into types.
const MAX_DEPTH: usize = 1000;

/// The annotations of a primitive or fixed type.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Annotations {
    pub logical_type: Option<String>,
    pub precision: Option<i32>,
    pub scale: Option<i32>,
    pub adjust_to_utc: Option<bool>,
}

impl Annotations {
    pub(super) fn logical(name: &str) -> Self {
        Self {
            logical_type: Some(name.to_owned()),
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Schema {
    Null,
    Boolean,
    Int(Annotations),
    Long(Annotations),
    Float,
    Double,
    String,
    Bytes(Annotations),
    Array {
        items: Box<Schema>,
        element_id: Option<i32>,
        logical_type: Option<String>,
    },
    Map {
        values: Box<Schema>,
        key_id: Option<i32>,
        value_id: Option<i32>,
    },
    Union(Vec<Schema>),
    /// A record, enum or fixed: its index in [`Document::named`].
    Named(usize),
}

impl Schema {
    /// A union of null and `schema`.
    pub(super) fn nullable(schema: Self) -> Self {
        Self::Union(vec![Self::Null, schema])
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Field {
    pub name: String,
    pub schema: Schema,
    pub id: Option<i32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum NamedType {
    Record(Vec<Field>),
    Enum(Vec<String>),
    Fixed { size: usize, annotations: Annotations },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Named {
    pub name: String,
    pub namespace: Option<String>,
    pub ty: NamedType,
}

/// A schema with the named types it refers to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Document {
    pub root: Schema,
    pub named: Vec<Named>,
}

/// `is_avro_id`.
pub(super) fn is_identifier(name: &[u8]) -> bool {
    !name.is_empty()
        && name.iter().enumerate().all(|(index, byte)| {
            byte.is_ascii_alphabetic() || *byte == b'_' || (index > 0 && byte.is_ascii_digit())
        })
}

pub(super) fn invalid_identifier() -> Error {
    Error::invalid_input("Invalid Avro identifier")
}

fn invalid(message: impl Into<String>) -> Error {
    Error::invalid_input(message.into())
}

struct Parser<'a> {
    doc: Doc<'a>,
    named: Vec<Named>,
    /// The latest type of each full name.
    names: HashMap<String, usize>,
}

impl Document {
    /// `avro_schema_from_json_length`.
    pub(super) fn parse(json: &[u8]) -> Result<Self> {
        let mut arena = JsonArena::default();
        let parsed = arena
            .read(json, false)
            .map_err(|error| invalid(format!("Error parsing JSON: {} at byte {}", error.msg, error.pos)))?;
        let mut parser = Parser {
            doc: arena.doc(),
            named: Vec::new(),
            names: HashMap::new(),
        };
        let root = parser.schema(parsed.root, None, 0)?;
        Ok(Self {
            root,
            named: parser.named,
        })
    }

    /// `avro_schema_to_json`. Every named type may occur only once.
    pub(super) fn to_json(&self) -> String {
        let mut out = String::new();
        self.write(&self.root, &mut out);
        out
    }

    fn write(&self, schema: &Schema, out: &mut String) {
        stack::grow(|| match schema {
            Schema::Null => out.push_str("\"null\""),
            Schema::Boolean => out.push_str("{\"type\":\"boolean\"}"),
            Schema::Float => out.push_str("{\"type\":\"float\"}"),
            Schema::Double => out.push_str("{\"type\":\"double\"}"),
            Schema::String => out.push_str("{\"type\":\"string\"}"),
            Schema::Int(annotations) => write_primitive("int", annotations, out),
            Schema::Long(annotations) => write_primitive("long", annotations, out),
            Schema::Bytes(annotations) => write_primitive("bytes", annotations, out),
            Schema::Array {
                items,
                element_id,
                logical_type,
            } => {
                out.push_str("{\"type\":\"array\"");
                write_number("element-id", *element_id, out);
                if let Some(name) = logical_type {
                    out.push_str(",\"logicalType\": \"");
                    out.push_str(name);
                    out.push('"');
                }
                out.push_str(",\"items\":");
                self.write(items, out);
                out.push('}');
            }
            Schema::Map {
                values,
                key_id,
                value_id,
            } => {
                out.push_str("{\"type\":\"map\"");
                write_number("key-id", *key_id, out);
                write_number("value-id", *value_id, out);
                out.push_str(",\"values\":");
                self.write(values, out);
                out.push('}');
            }
            Schema::Union(branches) => {
                out.push('[');
                for (index, branch) in branches.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    self.write(branch, out);
                }
                out.push(']');
            }
            Schema::Named(index) => self.write_named(&self.named[*index], out),
        });
    }

    fn write_named(&self, named: &Named, out: &mut String) {
        let kind = match named.ty {
            NamedType::Record(_) => "record",
            NamedType::Enum(_) => "enum",
            NamedType::Fixed { .. } => "fixed",
        };
        out.push_str("{\"type\":\"");
        out.push_str(kind);
        out.push_str("\",\"name\":\"");
        out.push_str(&named.name);
        out.push_str("\",");
        match &named.ty {
            NamedType::Record(fields) => {
                out.push_str("\"fields\":[");
                for (index, field) in fields.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    out.push_str("{\"name\":\"");
                    out.push_str(&field.name);
                    out.push_str("\",\"type\":");
                    self.write(&field.schema, out);
                    write_number("field-id", field.id, out);
                    out.push('}');
                }
                out.push_str("]}");
            }
            NamedType::Enum(symbols) => {
                out.push_str("\"symbols\":[");
                for (index, symbol) in symbols.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    out.push('"');
                    out.push_str(symbol);
                    out.push('"');
                }
                out.push_str("]}");
            }
            NamedType::Fixed { size, annotations } => {
                out.push_str("\"size\":");
                out.push_str(&size.to_string());
                write_annotations(annotations, out);
                out.push('}');
            }
        }
    }
}

fn write_number(key: &str, value: Option<i32>, out: &mut String) {
    if let Some(value) = value {
        out.push_str(",\"");
        out.push_str(key);
        out.push_str("\":");
        out.push_str(&value.to_string());
    }
}

fn write_annotations(annotations: &Annotations, out: &mut String) {
    if let Some(name) = &annotations.logical_type {
        out.push_str(",\"logicalType\":\"");
        out.push_str(name);
        out.push('"');
    }
    write_number("precision", annotations.precision, out);
    write_number("scale", annotations.scale, out);
    if let Some(utc) = annotations.adjust_to_utc {
        out.push_str(if utc {
            ",\"adjust-to-utc\":true"
        } else {
            ",\"adjust-to-utc\":false"
        });
    }
}

fn write_primitive(name: &str, annotations: &Annotations, out: &mut String) {
    out.push_str("{\"type\":\"");
    out.push_str(name);
    out.push('"');
    write_annotations(annotations, out);
    out.push('}');
}

/// `qualify_name`.
fn qualified(name: &str, namespace: Option<&str>) -> String {
    match namespace {
        Some(namespace) if !name.contains('.') => format!("{namespace}.{name}"),
        _ => name.to_owned(),
    }
}

impl Parser<'_> {
    /// The value of `key`; the last one if it is repeated.
    fn get(&self, object: ValId, key: &str) -> Option<ValId> {
        if !self.doc.is_obj(object) {
            return None;
        }
        self.doc
            .obj_iter(object)
            .filter(|(name, _)| self.doc.str(*name) == key.as_bytes())
            .last()
            .map(|(_, value)| value)
    }

    fn text(&self, value: ValId) -> Option<String> {
        self.doc
            .is_str(value)
            .then(|| String::from_utf8_lossy(self.doc.str(value)).into_owned())
    }

    fn get_text(&self, object: ValId, key: &str) -> Option<String> {
        self.get(object, key).and_then(|value| self.text(value))
    }

    fn integer(&self, value: ValId) -> Option<i64> {
        match self.doc.tag(value) {
            tag::UINT => i64::try_from(self.doc.get_uint(value)).ok(),
            tag::SINT => Some(self.doc.get_sint(value)),
            _ => None,
        }
    }

    fn get_id(&self, object: ValId, key: &str) -> Option<i32> {
        self.get(object, key)
            .and_then(|value| self.integer(value))
            .map(|id| id as i32)
            .filter(|id| *id != i32::MAX)
    }

    fn annotations(&self, object: ValId) -> Annotations {
        Annotations {
            logical_type: self.get_text(object, "logicalType"),
            precision: self.get_id(object, "precision"),
            scale: self.get_id(object, "scale"),
            adjust_to_utc: None,
        }
    }

    /// The name and namespace of a named type.
    fn name(&self, object: ValId, kind: &str, parent: Option<&str>) -> Result<(String, Option<String>)> {
        let name = self
            .get_text(object, "name")
            .ok_or_else(|| invalid(format!("{kind} type must have a \"name\"")))?;
        let (name, namespace) = if let Some((namespace, name)) = name.rsplit_once('.') {
            (name.to_owned(), Some(namespace.to_owned()))
        } else if let Some(namespace) = self.get_text(object, "namespace") {
            (name, Some(namespace).filter(|namespace| !namespace.is_empty()))
        } else {
            (name, parent.map(str::to_owned))
        };
        if !is_identifier(name.as_bytes()) {
            return Err(invalid_identifier());
        }
        Ok((name, namespace))
    }

    /// Adds a named type before its members are read, which may refer to it.
    fn add(&mut self, name: String, namespace: Option<String>, ty: NamedType) -> usize {
        let index = self.named.len();
        self.names.insert(qualified(&name, namespace.as_deref()), index);
        self.named.push(Named { name, namespace, ty });
        index
    }

    /// `avro_schema_from_json_t`.
    fn schema(&mut self, value: ValId, namespace: Option<&str>, depth: usize) -> Result<Schema> {
        if depth > MAX_DEPTH {
            return Err(invalid(format!("Avro schema nesting exceeds {MAX_DEPTH} levels")));
        }
        stack::grow(|| self.schema_level(value, namespace, depth + 1))
    }

    fn schema_level(&mut self, value: ValId, namespace: Option<&str>, depth: usize) -> Result<Schema> {
        if self.doc.is_arr(value) {
            let branches = self
                .doc
                .arr_iter(value)
                .collect::<Vec<_>>()
                .into_iter()
                .map(|branch| self.schema(branch, namespace, depth))
                .collect::<Result<Vec<_>>>()?;
            if branches.is_empty() {
                return Err(invalid("Union type must have at least one branch"));
            }
            return Ok(Schema::Union(branches));
        }
        let ty = if self.doc.is_obj(value) {
            self.get_text(value, "type")
        } else {
            self.text(value)
        }
        .ok_or_else(|| invalid("\"type\" field must be a string"))?;
        Ok(match ty.as_str() {
            "null" => Schema::Null,
            "boolean" => Schema::Boolean,
            "int" => Schema::Int(Annotations {
                logical_type: self.get_text(value, "logicalType"),
                ..Annotations::default()
            }),
            "long" => {
                let logical_type = self.get_text(value, "logicalType");
                let adjust_to_utc = logical_type
                    .as_ref()
                    .and_then(|_| self.get(value, "adjust-to-utc"))
                    .map(|utc| self.doc.tag(utc) == tag::TRUE);
                Schema::Long(Annotations {
                    logical_type,
                    adjust_to_utc,
                    ..Annotations::default()
                })
            }
            "float" => Schema::Float,
            "double" => Schema::Double,
            "string" => Schema::String,
            "bytes" => Schema::Bytes(self.annotations(value)),
            "array" => {
                let items = self
                    .get(value, "items")
                    .ok_or_else(|| invalid("Array type must have \"items\""))?;
                Schema::Array {
                    items: Box::new(self.schema(items, namespace, depth)?),
                    element_id: self.get_id(value, "element-id"),
                    logical_type: self.get_text(value, "logicalType"),
                }
            }
            "map" => {
                let values = self
                    .get(value, "values")
                    .ok_or_else(|| invalid("Map type must have \"values\""))?;
                Schema::Map {
                    values: Box::new(self.schema(values, namespace, depth)?),
                    key_id: self.get_id(value, "key-id"),
                    value_id: self.get_id(value, "value-id"),
                }
            }
            "record" => self.record(value, namespace, depth)?,
            "enum" => self.enumeration(value, namespace)?,
            "fixed" => {
                let size = self
                    .get(value, "size")
                    .and_then(|size| self.integer(size))
                    .ok_or_else(|| invalid("Fixed type must have a \"size\""))?;
                let (name, namespace) = self.name(value, "Fixed", namespace)?;
                let size = usize::try_from(size).map_err(|_| invalid("Fixed type must have a \"size\""))?;
                let annotations = self.annotations(value);
                Schema::Named(self.add(name, namespace, NamedType::Fixed { size, annotations }))
            }
            name => match self.names.get(&qualified(name, namespace)) {
                Some(index) => Schema::Named(*index),
                None => return Err(invalid(format!("Unknown Avro \"type\": {name}"))),
            },
        })
    }

    fn record(&mut self, value: ValId, parent: Option<&str>, depth: usize) -> Result<Schema> {
        if self.get_text(value, "name").is_none() {
            return Err(invalid("Record type must have a \"name\""));
        }
        let fields = self
            .get(value, "fields")
            .filter(|fields| self.doc.is_arr(*fields))
            .ok_or_else(|| invalid("Record type must have \"fields\""))?;
        let (name, namespace) = self.name(value, "Record", parent)?;
        let record = self.add(name, namespace.clone(), NamedType::Record(Vec::new()));
        let fields = self
            .doc
            .arr_iter(fields)
            .collect::<Vec<_>>()
            .into_iter()
            .enumerate()
            .map(|(index, field)| {
                let member = |key: &str| {
                    self.get(field, key)
                        .ok_or_else(|| invalid(format!("Record field {index} must have a \"{key}\"")))
                };
                if !self.doc.is_obj(field) {
                    return Err(invalid(format!("Record field {index} must be an array")));
                }
                let name = member("name")?;
                let ty = member("type")?;
                let schema = self.schema(ty, namespace.as_deref(), depth)?;
                let name = self
                    .text(name)
                    .filter(|name| is_identifier(name.as_bytes()))
                    .ok_or_else(invalid_identifier)?;
                Ok(Field {
                    name,
                    schema,
                    id: self.get_id(field, "field-id"),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        self.named[record].ty = NamedType::Record(fields);
        Ok(Schema::Named(record))
    }

    fn enumeration(&mut self, value: ValId, parent: Option<&str>) -> Result<Schema> {
        if self.get_text(value, "name").is_none() {
            return Err(invalid("Enum type must have a \"name\""));
        }
        let symbols = self
            .get(value, "symbols")
            .filter(|symbols| self.doc.is_arr(*symbols))
            .ok_or_else(|| invalid("Enum type must have \"symbols\""))?;
        if self.doc.arr_size(symbols) == 0 {
            return Err(invalid("Enum type must have at least one symbol"));
        }
        let (name, namespace) = self.name(value, "Enum", parent)?;
        let symbols = self
            .doc
            .arr_iter(symbols)
            .enumerate()
            .map(|(index, symbol)| {
                self.text(symbol)
                    .ok_or_else(|| invalid(format!("Enum symbol {index} must be a string")))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Schema::Named(self.add(name, namespace, NamedType::Enum(symbols))))
    }
}

#[cfg(test)]
mod tests {
    use super::{Document, NamedType, Schema};

    fn error(json: &str) -> String {
        Document::parse(json.as_bytes()).unwrap_err().to_string()
    }

    #[test]
    fn writes_the_form_of_the_avro_c_library() {
        let json = r#"{"name":"root","type":"record","fields":[
            {"type":["null","int"],"name":"a","field-id":-5},
            {"name":"b","type":{"type":"array","logicalType":"map","element-id":3,"items":"long"}},
            {"name":"c","type":{"type":"fixed","name":"c","size":4,"scale":2,"precision":9,"logicalType":"decimal"}},
            {"name":"d","type":{"adjust-to-utc":true,"type":"long","logicalType":"timestamp-micros"}},
            {"name":"e","type":"null"}]}"#;
        let document = Document::parse(json.as_bytes()).unwrap();
        assert_eq!(
            document.to_json(),
            concat!(
                r#"{"type":"record","name":"root","fields":["#,
                r#"{"name":"a","type":["null",{"type":"int"}],"field-id":-5},"#,
                r#"{"name":"b","type":{"type":"array","element-id":3,"logicalType": "map","items":{"type":"long"}}},"#,
                r#"{"name":"c","type":{"type":"fixed","name":"c","size":4,"logicalType":"decimal","precision":9,"scale":2}},"#,
                r#"{"name":"d","type":{"type":"long","logicalType":"timestamp-micros","adjust-to-utc":true}},"#,
                r#"{"name":"e","type":"null"}]}"#
            )
        );
    }

    #[test]
    fn resolves_names_within_namespaces() {
        let json = r#"{"name":"a.b.root","type":"record","fields":[
            {"name":"x","type":{"type":"enum","name":"color","symbols":["RED"]}},
            {"name":"y","type":"color"},
            {"name":"z","type":["null","a.b.root"]}]}"#;
        let document = Document::parse(json.as_bytes()).unwrap();
        let NamedType::Record(fields) = &document.named[0].ty else {
            panic!("the root is not a record");
        };
        assert_eq!(document.named[0].namespace.as_deref(), Some("a.b"));
        assert_eq!(fields[0].schema, fields[1].schema);
        assert_eq!(fields[2].schema, Schema::nullable(Schema::Named(0)));
    }

    #[test]
    fn reports_malformed_schemas() {
        for (json, message) in [
            ("5", "\"type\" field must be a string"),
            ("\"strin\"", "Unknown Avro \"type\": strin"),
            ("[]", "Union type must have at least one branch"),
            (r#"{"type":"array"}"#, "Array type must have \"items\""),
            (r#"{"type":"map"}"#, "Map type must have \"values\""),
            (
                r#"{"type":"record","fields":[]}"#,
                "Record type must have a \"name\"",
            ),
            (
                r#"{"type":"record","name":"a"}"#,
                "Record type must have \"fields\"",
            ),
            (
                r#"{"type":"record","name":"a b","fields":[]}"#,
                "Invalid Avro identifier",
            ),
            (
                r#"{"type":"enum","name":"a","symbols":[]}"#,
                "Enum type must have at least one symbol",
            ),
            (
                r#"{"type":"fixed","name":"a"}"#,
                "Fixed type must have a \"size\"",
            ),
        ] {
            assert!(error(json).contains(message), "{json}: {}", error(json));
        }
        let deep = format!(
            "{}\"int\"{}",
            r#"{"type":"array","items":"#.repeat(2000),
            "}".repeat(2000)
        );
        assert!(error(&deep).contains("nesting exceeds 1000 levels"));
    }
}
