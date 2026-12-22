//! The options of `COPY ... TO` an Avro file, and the schema they and the columns make.

use std::collections::{HashMap, HashSet};

use roastedduck_common::{ByteString, CaseInsensitiveMap, Error, ErrorKind, Result, byte_format, stack};
use roastedduck_csv::multi_file::schema::type_id_name;
use roastedduck_function::cast::{CastFunctionSet, ValueCast};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

use super::schema::{Annotations, Document, Field, Named, NamedType, Schema, is_identifier};

/// The only field of a STRUCT without fields.
pub(super) const EMPTY_STRUCT_MARKER: &[u8] = b"__duckdb_empty_struct_marker";
const FIELD_ID: &[u8] = b"__duckdb_field_id";
const NULLABLE: &[u8] = b"__duckdb_nullable";

/// The options of the statement by name, and which of them are known.
pub(super) struct Options<'a> {
    options: Vec<(&'a ByteString, &'a [Value], bool)>,
}

/// An option without a value reads as true.
fn is_bare(values: &[Value]) -> bool {
    match values {
        [] => true,
        [value] => value.logical_type() == &LogicalType::BOOLEAN && value.as_bool() == Some(true),
        _ => false,
    }
}

impl<'a> Options<'a> {
    pub(super) fn new(options: &'a CaseInsensitiveMap<Vec<Value>, ByteString>) -> Self {
        let mut options: Vec<_> = options
            .iter()
            .map(|(name, values)| (name, values.as_slice(), false))
            .collect();
        options.sort_by_key(|(name, _, _)| name.to_ascii_lowercase());
        Self { options }
    }

    fn find(&mut self, name: &str) -> Option<&'a [Value]> {
        let (_, values, known) = self
            .options
            .iter_mut()
            .find(|(option, _, _)| option.eq_ignore_ascii_case(name.as_bytes()))?;
        *known = true;
        Some(values)
    }

    fn find_value(&mut self, name: &str) -> Result<Option<Value>> {
        let Some(values) = self.find(name) else {
            return Ok(None);
        };
        if is_bare(values) {
            return Err(Error::invalid_input(format!(
                "{name} can not be provided without a value"
            )));
        }
        Ok(Some(single(values)))
    }

    /// `VerifyAllRecognized`.
    pub(super) fn verify(&self) -> Result<()> {
        let mut unknown = Vec::new();
        for (name, values, known) in &self.options {
            if *known {
                continue;
            }
            unknown.push(if is_bare(values) {
                byte_format!("key: \"{name}\"")
            } else {
                let value = single(values).to_varchar_bytes()?;
                byte_format!("key: \"{name}\" with value: '{value}'")
            });
        }
        if unknown.is_empty() {
            return Ok(());
        }
        Err(Error::new_bytes(
            ErrorKind::InvalidConfiguration,
            byte_format!(
                "The following option(s) are not recognized: {}",
                ByteString::join(&unknown, b", ")
            ),
        ))
    }

    /// `CreateJSONMetadata`.
    pub(super) fn metadata(&mut self) -> Result<Vec<(ByteString, ByteString)>> {
        let Some(value) = self.find_value("METADATA")? else {
            return Ok(Vec::new());
        };
        let fields = value
            .logical_type()
            .struct_children()
            .filter(|_| value.logical_type().id() == LogicalTypeId::Struct)
            .ok_or_else(|| {
                Error::invalid_input(
                    "'METADATA' is expected to be provided as a STRUCT of key-value string metadata",
                )
            })?;
        let mut metadata = Vec::with_capacity(fields.len());
        for ((name, _), value) in fields.iter().zip(value.children().unwrap_or_default()) {
            // The header has these already, and must not have them twice.
            if matches!(name.as_bytes(), b"avro.codec" | b"avro.schema") {
                return Err(Error::invalid_input(byte_format!(
                    "The key '{name}' of METADATA is reserved for the Avro format"
                )));
            }
            metadata.push((name.clone(), value.to_varchar_bytes()?));
        }
        Ok(metadata)
    }

    /// `ParseCodec`: the name in lower case, which is only known to be a codec when a file is
    /// written.
    pub(super) fn codec(&mut self) -> Result<ByteString> {
        let Some(value) = self.find_value("CODEC")? else {
            return Ok("null".into());
        };
        match value.as_bytes() {
            Some(name) if value.logical_type().id() == LogicalTypeId::Varchar => Ok(if name.is_empty() {
                "null".into()
            } else {
                name.to_ascii_lowercase().into()
            }),
            _ => Err(Error::invalid_input(
                "'CODEC' is expected to be provided as VARCHAR (e.g. 'deflate', 'null')",
            )),
        }
    }

    /// The schema of a file with these columns.
    pub(super) fn schema(
        &mut self,
        casts: &CastFunctionSet,
        names: &[ByteString],
        types: &[LogicalType],
    ) -> Result<Document> {
        let ids = match self.find_value("FIELD_IDS")? {
            Some(value) => FieldIds::parse(casts, &value, names, types)?,
            None => FieldIds::default(),
        };
        let root_name = match self.find_value("ROOT_NAME")? {
            None => "root".into(),
            Some(value) => value
                .as_bytes()
                .filter(|_| value.logical_type().id() == LogicalTypeId::Varchar)
                .map(ByteString::from)
                .ok_or_else(|| {
                    Error::invalid_input(
                        "'ROOT_NAME' is expected to be provided as VARCHAR, this is used for the name of the top level 'record'",
                    )
                })?,
        };
        let sanitize = match self.find("SANITIZE_FIELD_NAMES") {
            None => false,
            Some([]) => true,
            Some(values) => single(values).as_bool().ok_or_else(|| {
                Error::invalid_input("SANITIZE_FIELD_NAMES requires a non-NULL BOOLEAN value")
            })?,
        };
        let mut builder = SchemaBuilder {
            sanitize,
            ..SchemaBuilder::default()
        };
        builder.reserve(&root_name)?;
        let columns = names.iter().zip(types);
        let fields = builder.fields(columns, &ids)?;
        let root = builder.name(&root_name, NamedType::Record(fields));
        Ok(Document {
            root,
            named: builder.named,
        })
    }
}

/// The value of an option, an unnamed STRUCT if several are given.
fn single(values: &[Value]) -> Value {
    match values {
        [value] => value.clone(),
        _ => Value::struct_value(values.iter().map(|value| ("".into(), value.clone())).collect()),
    }
}

/// The part of `FIELD_IDS` for one column or nested field.
#[derive(Debug, Default)]
struct FieldId {
    id: Option<i32>,
    required: bool,
    children: FieldIds,
}

/// The part of `FIELD_IDS` for some columns or nested fields, by their names in lower case.
#[derive(Debug, Default)]
struct FieldIds(HashMap<ByteString, FieldId>);

/// `GetChildNameToTypeMap`.
fn nested_columns(ty: &LogicalType) -> Result<Option<Vec<(ByteString, LogicalType)>>> {
    let nested =
        |name: &str, ty: Option<&LogicalType>| (name.into(), ty.cloned().unwrap_or(LogicalType::SQLNULL));
    Ok(match ty.id() {
        LogicalTypeId::List => Some(vec![nested("list", ty.child_type())]),
        LogicalTypeId::Map => {
            let (key, value) = ty.map_key_value().unzip();
            Some(vec![nested("key", key), nested("value", value)])
        }
        LogicalTypeId::Struct => {
            let children = ty.struct_children().unwrap_or_default();
            if children.iter().any(|(name, _)| name.as_bytes() == FIELD_ID) {
                return Err(Error::binder(
                    "Cannot have column named \"__duckdb_field_id\" with FIELD_IDS",
                ));
            }
            Some(children.to_vec())
        }
        _ => None,
    })
}

impl FieldIds {
    fn find(&self, name: &[u8]) -> Option<&FieldId> {
        if self.0.is_empty() {
            return None;
        }
        self.0.get(&ByteString::from(name.to_ascii_lowercase()))
    }

    /// `FieldIDUtils::ParseFieldIds`.
    fn parse(
        casts: &CastFunctionSet,
        value: &Value,
        names: &[ByteString],
        types: &[LogicalType],
    ) -> Result<Self> {
        if names.iter().any(|name| name.as_bytes() == FIELD_ID) {
            return Err(Error::binder(
                "Cannot have a column named \"__duckdb_field_id\" when writing FIELD_IDS",
            ));
        }
        let columns: Vec<_> = names.iter().cloned().zip(types.iter().cloned()).collect();
        Self::parse_fields(casts, value, &columns, &mut HashSet::new())
    }

    /// `GetFieldIDs`.
    fn parse_fields(
        casts: &CastFunctionSet,
        value: &Value,
        columns: &[(ByteString, LogicalType)],
        unique: &mut HashSet<i32>,
    ) -> Result<Self> {
        let Some(entries) = struct_entries(value) else {
            return Err(Error::binder(
                "Expected FIELD_IDS to be a STRUCT, e.g., {col1: 42, col2: {__duckdb_field_id: 43, nested_col: 44}, col3: 44}",
            ));
        };
        let mut ids = HashMap::new();
        for (name, value) in entries {
            let name = ByteString::from(name.to_ascii_lowercase());
            if matches!(name.as_bytes(), FIELD_ID | NULLABLE) {
                continue;
            }
            let Some((_, ty)) = columns
                .iter()
                .find(|(column, _)| column.eq_ignore_ascii_case(&name))
            else {
                let names: Vec<_> = columns
                    .iter()
                    .map(|(name, _)| name.to_ascii_lowercase())
                    .collect();
                return Err(Error::binder(byte_format!(
                    "Column name \"{name}\" specified in FIELD_IDS not found. Consider using WRITE_PARTITION_COLUMNS if this column is a partition column. Available column names: [{}]",
                    ByteString::join(&names, b", ")
                )));
            };
            let mut field = FieldId::default();
            let mut nested = false;
            let id = match struct_entries(value) {
                None => Some(value),
                Some(entries) => {
                    let mut id = None;
                    for (key, value) in entries {
                        match key.as_bytes() {
                            FIELD_ID => id = Some(value),
                            NULLABLE => {
                                let nullable = cast(casts, value, &LogicalType::BOOLEAN)?;
                                field.required = !nullable.as_bool().ok_or_else(value_is_null)?;
                            }
                            _ => nested = true,
                        }
                    }
                    id
                }
            };
            if let Some(id) = id {
                let id = cast(casts, id, &LogicalType::INTEGER)?
                    .as_i32()
                    .ok_or_else(value_is_null)?;
                if !unique.insert(id) {
                    return Err(Error::binder(format!(
                        "Duplicate field_id {id} found in FIELD_IDS"
                    )));
                }
                field.id = Some(id);
            }
            if nested {
                let Some(columns) = nested_columns(ty)? else {
                    return Err(Error::binder(byte_format!(
                        "Column \"{name}\" with type \"{}\" cannot have a nested FIELD_IDS specification",
                        type_id_name(ty)
                    )));
                };
                field.children = Self::parse_fields(casts, value, &columns, unique)?;
            }
            ids.insert(name, field);
        }
        Ok(Self(ids))
    }
}

/// The fields of a STRUCT value.
fn struct_entries(value: &Value) -> Option<impl Iterator<Item = (&ByteString, &Value)>> {
    let ty = value.logical_type();
    let names = ty
        .struct_children()
        .filter(|_| ty.id() == LogicalTypeId::Struct)?;
    let values = value.children().unwrap_or_default();
    Some(names.iter().map(|(name, _)| name).zip(values))
}

fn value_is_null() -> Error {
    Error::invalid_input("value is NULL")
}

fn cast(casts: &CastFunctionSet, value: &Value, ty: &LogicalType) -> Result<Value> {
    value.try_cast_as(casts, ty, false).map_err(|error| {
        Error::invalid_input(byte_format!(
            "Failed to cast value: {}",
            error.raw_message_bytes()
        ))
    })
}

/// `JSONSchemaGenerator`.
#[derive(Default)]
struct SchemaBuilder {
    sanitize: bool,
    named: Vec<Named>,
    /// The names of the named types.
    names: HashSet<ByteString>,
    /// The number of the next generated name.
    generated: usize,
}

impl SchemaBuilder {
    /// `VerifyAvroName` and `VerifyNamedSchemaUniqueness`.
    fn reserve(&mut self, name: &ByteString) -> Result<()> {
        if !name.is_empty() && !is_identifier(name) {
            return Err(Error::invalid_input(byte_format!(
                "'{name}' is not a valid Avro identifier\nThe identifier has to match the regex: [A-Za-z_][A-Za-z0-9_]*"
            )));
        }
        if !self.names.insert(name.clone()) {
            return Err(Error::binder(byte_format!(
                "Avro schema by the name of '{name}' already exists, names of 'record', 'enum' and 'fixed' types have to be distinct"
            )));
        }
        Ok(())
    }

    fn name(&mut self, name: &[u8], ty: NamedType) -> Schema {
        self.named.push(Named {
            name: String::from_utf8_lossy(name).into_owned(),
            namespace: None,
            ty,
        });
        Schema::Named(self.named.len() - 1)
    }

    /// A type that needs a name: `preset`, or a new one.
    fn named_type(&mut self, preset: Option<ByteString>, ty: NamedType) -> Result<Schema> {
        let name = match preset {
            Some(name) => name,
            None => {
                let kind = if matches!(ty, NamedType::Record(_)) {
                    "record"
                } else {
                    "fixed"
                };
                self.generated += 1;
                format!("{kind}{}", self.generated - 1).into()
            }
        };
        self.reserve(&name)?;
        Ok(self.name(&name, ty))
    }

    fn fields<'a>(
        &mut self,
        columns: impl Iterator<Item = (&'a ByteString, &'a LogicalType)>,
        ids: &FieldIds,
    ) -> Result<Vec<Field>> {
        // The columns by the names they are written with.
        let mut written = HashMap::new();
        let mut fields = Vec::new();
        for (column, ty) in columns {
            let name = if self.sanitize {
                let name = sanitized(column)?;
                if let Some(other) = written.insert(name.clone(), column) {
                    return Err(Error::binder(byte_format!(
                        "SANITIZE_FIELD_NAMES maps both '{other}' and '{column}' to '{name}' in the same Avro record"
                    )));
                }
                name
            } else {
                column.clone()
            };
            let id = ids.find(column);
            let schema_name = match id.and_then(|field| field.id) {
                Some(id) if ty.id() == LogicalTypeId::Struct => format!("r{id}").into(),
                _ => name.clone(),
            };
            fields.push(Field {
                name: String::from_utf8_lossy(&name).into_owned(),
                schema: self.field_type(ty, id, Some(schema_name))?,
                id: id.and_then(|field| field.id),
            });
        }
        Ok(fields)
    }

    /// The type of a field or list element, a union with null unless the field is required.
    fn field_type(
        &mut self,
        ty: &LogicalType,
        id: Option<&FieldId>,
        name: Option<ByteString>,
    ) -> Result<Schema> {
        let schema = stack::grow(|| self.create(ty, id, name))?;
        Ok(match schema {
            Schema::Null => Schema::Null,
            schema if id.is_some_and(|field| field.required) => schema,
            schema => Schema::nullable(schema),
        })
    }

    /// `CreateJSONType`.
    fn create(&mut self, ty: &LogicalType, id: Option<&FieldId>, name: Option<ByteString>) -> Result<Schema> {
        use LogicalTypeId as Id;

        let nested = |name: &[u8]| id.and_then(|field| field.children.find(name));
        let time = |logical_type: &str, utc: bool| Annotations {
            adjust_to_utc: utc.then_some(true),
            ..Annotations::logical(logical_type)
        };
        Ok(match ty.id() {
            Id::SqlNull => Schema::Null,
            Id::Boolean => Schema::Boolean,
            // DuckDB writes no integers but INTEGER and BIGINT.
            Id::TinyInt | Id::SmallInt | Id::Integer | Id::UTinyInt | Id::USmallInt => {
                Schema::Int(Annotations::default())
            }
            Id::BigInt | Id::UInteger => Schema::Long(Annotations::default()),
            Id::Float => Schema::Float,
            Id::Double => Schema::Double,
            Id::Varchar => Schema::String,
            Id::Blob => Schema::Bytes(Annotations::default()),
            Id::Date => Schema::Int(time("date", false)),
            Id::Time => Schema::Long(time("time-micros", false)),
            Id::Timestamp | Id::TimestampMs | Id::TimestampSec => {
                Schema::Long(time("timestamp-micros", false))
            }
            Id::TimestampTz => Schema::Long(time("timestamp-micros", true)),
            Id::TimestampNs => Schema::Long(time("timestamp-nanos", false)),
            Id::TimestampTzNs => Schema::Long(time("timestamp-nanos", true)),
            Id::Uuid => self.named_type(
                name,
                NamedType::Fixed {
                    size: 16,
                    annotations: Annotations::logical("uuid"),
                },
            )?,
            Id::Decimal => {
                let (width, scale) = ty
                    .decimal_properties()
                    .ok_or_else(|| Error::internal("DECIMAL without its width"))?;
                self.named_type(
                    name,
                    NamedType::Fixed {
                        size: decimal_size(width),
                        annotations: Annotations {
                            precision: Some(i32::from(width)),
                            scale: Some(i32::from(scale)),
                            ..Annotations::logical("decimal")
                        },
                    },
                )?
            }
            Id::Struct => {
                let children = ty.struct_children().unwrap_or_default();
                let columns = children
                    .iter()
                    .filter(|(name, _)| name.as_bytes() != EMPTY_STRUCT_MARKER)
                    .map(|(name, ty)| (name, ty));
                let none = FieldIds::default();
                let fields = self.fields(columns, id.map_or(&none, |field| &field.children))?;
                self.named_type(name, NamedType::Record(fields))?
            }
            Id::List => {
                let child = ty
                    .child_type()
                    .ok_or_else(|| Error::internal("LIST without its child type"))?;
                let element = nested(b"list");
                let element_id = element.and_then(|field| field.id);
                let name = element_id
                    .filter(|_| child.id() == Id::Struct)
                    .map(|id| format!("r{id}").into());
                Schema::Array {
                    items: Box::new(self.field_type(child, element, name)?),
                    element_id,
                    logical_type: None,
                }
            }
            Id::Map => {
                let (key, value) = ty
                    .map_key_value()
                    .ok_or_else(|| Error::internal("MAP without its key type"))?;
                let field_id = |name: &[u8]| nested(name).and_then(|field| field.id);
                let name = field_id(b"key")
                    .zip(field_id(b"value"))
                    .map(|(key, value)| format!("k{key}_v{value}").into());
                let entry = LogicalType::struct_type(vec![
                    ("key".into(), key.clone()),
                    ("value".into(), value.clone()),
                ]);
                Schema::Array {
                    items: Box::new(self.create(&entry, id, name)?),
                    element_id: None,
                    logical_type: Some("map".into()),
                }
            }
            _ => {
                return Err(Error::not_implemented(format!(
                    "Can't convert logical type '{ty}' to Avro type"
                )));
            }
        })
    }
}

/// `MinBytesRequiredForDecimal`: the bytes of a signed number of `width` digits.
pub(super) fn decimal_size(width: u8) -> usize {
    let largest = 10u128.pow(u32::from(width)) - 1;
    let bits = u128::BITS - largest.leading_zeros() + 1;
    bits.div_ceil(8) as usize
}

/// `SanitizeFieldName`: escapes the bytes that identifiers cannot have like Iceberg does.
fn sanitized(name: &[u8]) -> Result<ByteString> {
    if name.is_empty() {
        return Err(Error::invalid_input("Cannot sanitize an empty Avro field name"));
    }
    let mut result = Vec::with_capacity(name.len());
    for (index, &byte) in name.iter().enumerate() {
        if byte.is_ascii_digit() && index == 0 {
            result.extend([b'_', byte]);
        } else if byte.is_ascii_alphanumeric() || byte == b'_' {
            result.push(byte);
        } else {
            result.extend_from_slice(format!("_x{byte:X}").as_bytes());
        }
    }
    Ok(result.into())
}

#[cfg(test)]
mod tests {
    use super::{decimal_size, sanitized};

    #[test]
    fn decimals_take_the_fewest_bytes() {
        let sizes: Vec<_> = [1, 2, 3, 4, 5, 9, 18, 19, 38].map(decimal_size).into();
        assert_eq!(sizes, [1, 1, 2, 2, 3, 4, 8, 9, 16]);
    }

    #[test]
    fn escapes_names() {
        assert_eq!(sanitized(b"1a-b").unwrap().as_bytes(), b"_1a_x2Db");
        assert_eq!(sanitized("é".as_bytes()).unwrap().as_bytes(), b"_xC3_xA9");
        assert!(sanitized(b"").is_err());
    }
}
