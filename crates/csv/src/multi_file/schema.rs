//! The MAP of input identifiers to output names, types and defaults
//! shared by the CSV, JSON and Parquet readers.

use roastedduck_common::{Error, Result};
use roastedduck_planner::ClientContext;
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

/// One column of the `schema` parameter (`SchemaColumn`).
#[derive(Clone, Debug)]
pub struct SchemaColumn {
    /// The field id (INTEGER) or name (VARCHAR) the column is matched by.
    pub identifier: roastedduck_types::Value,
    pub name: roastedduck_common::ByteString,
    pub logical_type: LogicalType,
    pub default_value: roastedduck_types::Value,
    /// Explicit child identifiers and defaults in output field order.
    pub children: Vec<SchemaColumn>,
}

/// `LogicalTypeIdToString` of a type.
pub fn type_id_name(ty: &LogicalType) -> String {
    match ty.id() {
        LogicalTypeId::List => "LIST".to_owned(),
        LogicalTypeId::Map => "MAP".to_owned(),
        LogicalTypeId::Struct => "STRUCT".to_owned(),
        LogicalTypeId::Array => "ARRAY".to_owned(),
        LogicalTypeId::Decimal => "DECIMAL".to_owned(),
        LogicalTypeId::Enum => "ENUM".to_owned(),
        _ => ty.to_string(),
    }
}

pub fn remappable(ty: &LogicalType) -> bool {
    matches!(
        ty.id(),
        LogicalTypeId::Struct | LogicalTypeId::List | LogicalTypeId::Map
    )
}

pub fn mapping_fields(ty: &LogicalType) -> Vec<(roastedduck_common::ByteString, LogicalType)> {
    match ty.id() {
        LogicalTypeId::Struct => ty.struct_children().unwrap_or_default().to_vec(),
        LogicalTypeId::List => ty
            .child_type()
            .map(|child| vec![("list".into(), child.clone())])
            .unwrap_or_default(),
        LogicalTypeId::Map => ty
            .map_key_value()
            .map(|(key, value)| vec![("key".into(), key.clone()), ("value".into(), value.clone())])
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// `VerifyParquetSchemaParameter` and `SchemaColumn::FromSchemaValue`: the
/// columns of the `schema` parameter, a MAP from field id (or name) to
/// `{name, type, default_value}`.
pub fn parse_schema_parameter(value: &Value, context: &ClientContext) -> Result<Vec<SchemaColumn>> {
    parse_schema_map(value, context, None)
}

fn parse_schema_map(
    value: &Value,
    context: &ClientContext,
    root_key: Option<&LogicalType>,
) -> Result<Vec<SchemaColumn>> {
    use roastedduck_function::cast::ValueCast as _;
    let map_type = value.logical_type();
    if map_type.id() != LogicalTypeId::Map {
        if root_key.is_some() {
            return Err(Error::binder(format!(
                "'schema' 'children' expects a value of type MAP, not {map_type}"
            )));
        }
        return Err(Error::invalid_input(roastedduck_common::byte_format!(
            "'schema' expects a value of type MAP, not {}",
            type_id_name(map_type)
        )));
    }
    let (key_type, value_type) = map_type
        .map_key_value()
        .ok_or_else(|| Error::internal("MAP type without key/value"))?;
    if value_type.id() != LogicalTypeId::Struct {
        if root_key.is_some() {
            return Err(Error::binder(format!(
                "'schema' 'children' expects a STRUCT as the value type of the map, not {value_type}"
            )));
        }
        return Err(Error::invalid_input(
            "'schema' expects a STRUCT as the value type of the map",
        ));
    }
    let children = value_type.struct_children().unwrap_or_default();
    if !(3..=4).contains(&children.len()) {
        return Err(Error::invalid_input(format!(
            "'schema' expects the STRUCT to have 3 or 4 fields, 'name', 'type', 'default_value' and optionally 'children', not {}",
            children.len()
        )));
    }
    if children
        .get(3)
        .is_some_and(|(name, _)| !name.eq_ignore_ascii_case("children"))
    {
        return Err(Error::invalid_input(
            "'schema' expects the fourth field of the struct to be called 'children'",
        ));
    }
    if let Some(root) = root_key
        && key_type != root
    {
        return Err(Error::binder(format!(
            "'schema' 'children' key type must match the root schema key type {root}, not {key_type}"
        )));
    }
    if !children[0].0.eq_ignore_ascii_case("name") {
        return Err(Error::invalid_input(
            "'schema' expects the first field of the struct to be called 'name'",
        ));
    }
    if children[0].1.id() != LogicalTypeId::Varchar {
        return Err(Error::invalid_input(roastedduck_common::byte_format!(
            "'schema' expects the 'name' field to be of type VARCHAR, not {}",
            type_id_name(&children[0].1)
        )));
    }
    if !children[1].0.eq_ignore_ascii_case("type") {
        return Err(Error::invalid_input(
            "'schema' expects the second field of the struct to be called 'type'",
        ));
    }
    if children[1].1.id() != LogicalTypeId::Varchar {
        return Err(Error::invalid_input(roastedduck_common::byte_format!(
            "'schema' expects the 'type' field to be of type VARCHAR, not {}",
            type_id_name(&children[1].1)
        )));
    }
    if !children[2].0.eq_ignore_ascii_case("default_value") {
        return Err(Error::invalid_input(
            "'schema' expects the third field of the struct to be called 'default_value'",
        ));
    }
    if !matches!(key_type.id(), LogicalTypeId::Integer | LogicalTypeId::Varchar) {
        return Err(Error::invalid_input(roastedduck_common::byte_format!(
            "'schema' expects the value type of the map to be either INTEGER or VARCHAR, not {}",
            type_id_name(key_type)
        )));
    }
    let entries = value.children().unwrap_or_default();
    if entries.is_empty() && root_key.is_none() {
        return Err(Error::binder("Parquet schema cannot be empty"));
    }
    let mut columns = Vec::with_capacity(entries.len());
    for entry in entries {
        let parts = entry.children().unwrap_or_default();
        let (Some(identifier), Some(definition)) = (parts.first(), parts.get(1)) else {
            return Err(Error::internal("malformed MAP entry in the file schema"));
        };
        if definition.is_null() {
            return Err(Error::binder("'schema' definition cannot be NULL"));
        }
        let fields = definition.children().unwrap_or_default();
        let text = |index: usize| {
            fields
                .get(index)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_default()
        };
        let name = fields
            .first()
            .map(Value::to_varchar_bytes)
            .transpose()?
            .unwrap_or_default();
        let logical_type = crate::read_csv::transform_string_to_logical_type(context, &text(1))?;
        let default = fields.get(2).cloned().unwrap_or_default();
        let default_value = default
            .try_cast_as(&context.casts, &logical_type, false)
            .map_err(|_| {
                Error::binder(roastedduck_common::byte_format!(
                    "Unable to cast 'schema' default_value \"{}\" to {logical_type}",
                    default.to_varchar().unwrap_or_else(|_| "NULL".to_owned())
                ))
            })?;
        let mut children = Vec::new();
        if let Some(nested) = fields.get(3).filter(|v| !v.is_null()) {
            children = parse_schema_map(nested, context, Some(key_type))?;
            if !remappable(&logical_type) {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "'schema' column \"{name}\" of type {logical_type} cannot define nested children"
                )));
            }
            let expected = mapping_fields(&logical_type);
            if expected.len() != children.len() {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "'schema' column \"{name}\" of type {logical_type} expects {} child definitions, not {}",
                    expected.len(),
                    children.len()
                )));
            }
            for ((field, ty), child) in expected.iter().zip(&children) {
                let field = if logical_type.id() == LogicalTypeId::List {
                    b"element".as_slice()
                } else {
                    field.as_bytes()
                };
                if field != child.name.as_bytes() {
                    return Err(Error::binder(roastedduck_common::byte_format!(
                        "'schema' column \"{name}\" expects a child with name \"{field}\" (got \"{}\")",
                        child.name
                    )));
                }
                if ty != &child.logical_type {
                    return Err(Error::binder(roastedduck_common::byte_format!(
                        "'schema' column \"{name}\" expects a child with name \"{field}\" to have type \"{ty}\" (got \"{}\")",
                        child.logical_type
                    )));
                }
            }
        }
        columns.push(SchemaColumn {
            children,
            identifier: identifier.clone(),
            name,
            logical_type,
            default_value,
        });
    }
    Ok(columns)
}


impl SchemaColumn {
    /// CSV and JSON expose names rather than integer Parquet field IDs.
    pub fn source_name<'a>(
        &self,
        names: &'a [roastedduck_common::ByteString],
    ) -> Option<&'a roastedduck_common::ByteString> {
        let key = self.identifier.as_bytes()?;
        names.iter().find(|candidate| candidate.eq_ignore_ascii_case(key))
    }
}
