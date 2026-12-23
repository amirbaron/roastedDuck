//! VARIANT as the canonical `arrow.parquet.variant` extension (`ArrowVariant` of DuckDB's
//! `arrow_type_extension.cpp`): the Parquet encoding of the values in a struct of the binary fields
//! `metadata` and `value`.

use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_types::{LogicalType, LogicalTypeId, StringT, Vector, parquet_variant};

use crate::client_properties::ClientProperties;
use crate::converter::{SchemaField, binary_format};
use crate::duck_schema::{ArrowType, ArrowTypeInfo};
use crate::ffi::ArrowSchema;
use crate::schema_metadata::ArrowSchemaMetadata;
use crate::type_extension::{ArrowExtensionMetadata, ArrowTypeExtension, ArrowTypeExtensionData};

pub(crate) fn extension() -> ArrowTypeExtension {
    ArrowTypeExtension::with_callbacks(
        ArrowExtensionMetadata::new("arrow.parquet.variant", "", "", ""),
        populate_schema,
        get_type,
        data(parquet_variant::storage_type()),
    )
}

fn data(storage: LogicalType) -> ArrowTypeExtensionData {
    ArrowTypeExtensionData::with_conversions(LogicalType::variant(), storage, arrow_to_duck, duck_to_arrow)
}

/// `ArrowVariant::PopulateSchema`: the specification wants `metadata` without NULLs.
#[allow(clippy::unnecessary_wraps, reason = "the signature of extension callbacks")]
fn populate_schema(
    schema: &mut SchemaField,
    _: &LogicalType,
    options: &ClientProperties,
    extension: &ArrowTypeExtension,
) -> Result<()> {
    let metadata = ArrowSchemaMetadata::arrow_canonical_type(extension.info().extension_name());
    schema.set_metadata(metadata.serialize());
    schema.set_format(c"+s");
    for name in ["metadata", "value"] {
        let mut field = SchemaField::new(name);
        field.set_format(binary_format(options));
        if name == "metadata" {
            field.set_not_nullable();
        }
        schema.add_child(field);
    }
    Ok(())
}

/// `ArrowVariant::GetType`: the fields may come in either order, in any binary layout and encoded, so
/// the storage type of each column has the order of its own schema.
///
/// # Safety
/// `schema` must follow the C data interface.
unsafe fn get_type(schema: &ArrowSchema, format: &str, _: &ArrowSchemaMetadata) -> Result<ArrowType> {
    if format != "+s" {
        let format = if format.is_empty() { "(none)" } else { format };
        return Err(Error::invalid_input(format!(
            "arrow.parquet.variant column must have a struct storage type, got format '{format}'"
        )));
    }
    // SAFETY: guaranteed by the caller.
    let fields: Vec<_> = unsafe { schema.child_schemas() }
        // SAFETY: as above.
        .map(|field| (field, unsafe { field.name_string() }))
        .collect();
    for (index, (_, name)) in fields.iter().enumerate() {
        if name.as_bytes() == b"typed_value" {
            return Err(Error::not_implemented(
                "arrow.parquet.variant column with a 'typed_value' field (a shredded variant) is not supported yet",
            ));
        }
        let known = matches!(name.as_bytes(), b"metadata" | b"value");
        if !known || fields[..index].iter().any(|(_, earlier)| earlier == name) {
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "arrow.parquet.variant column has an unexpected or duplicate field '{}' (expected 'metadata' and \
                 'value')",
                name
            )));
        }
    }
    if fields.len() != 2 {
        return Err(Error::invalid_input(format!(
            "arrow.parquet.variant column must have a 'metadata' and a 'value' field, got {} children",
            fields.len()
        )));
    }
    let mut children = Vec::with_capacity(2);
    let mut storage = Vec::with_capacity(2);
    for (field, name) in fields {
        // SAFETY: as above.
        let child = unsafe { ArrowType::from_schema_with_dictionary(field) }?;
        let ty = child.duck_type(true);
        if ty.id() != LogicalTypeId::Blob {
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "arrow.parquet.variant field '{}' must be a binary type, got {}",
                name,
                ty
            )));
        }
        storage.push((name, LogicalType::BLOB));
        children.push(child);
    }
    let mut result = ArrowType::new(LogicalType::variant(), Some(ArrowTypeInfo::Struct(children)));
    result.extension_data = Some(Arc::new(data(LogicalType::struct_type(storage))));
    Ok(result)
}

/// `ArrowVariant::DuckToArrow`: a NULL row holds the shortest valid encoding, as its `metadata` may not
/// be NULL.
fn duck_to_arrow(source: &Vector, result: &mut Vector, count: usize) -> Result<()> {
    *result = parquet_variant::encode_vector(source, count)?;
    for row in 0..count {
        if source.is_null(row) {
            result.validity_mut().set_invalid(row, count);
        }
    }
    Ok(())
}

/// `ArrowVariant::ArrowToDuck`: the decoder reads the metadata and the value of a row from one blob.
fn arrow_to_duck(source: &Vector, result: &mut Vector, count: usize) -> Result<()> {
    let (Some(names), Some(fields)) = (source.logical_type().struct_children(), source.struct_children())
    else {
        return Err(Error::internal("arrow.parquet.variant storage without fields"));
    };
    let metadata_first = names
        .first()
        .is_some_and(|(name, _)| name.as_bytes() == b"metadata");
    let (metadata, value) = if metadata_first {
        (&fields[0], &fields[1])
    } else {
        (&fields[1], &fields[0])
    };
    let mut blobs = Vector::flat(LogicalType::BLOB, count.max(1));
    let mut bytes = Vec::new();
    for row in 0..count {
        if !result.validity().is_valid(row) || metadata.is_null(row) || value.is_null(row) {
            blobs.set_null(row);
            continue;
        }
        bytes.clear();
        bytes.extend_from_slice(metadata.string_bytes(row));
        bytes.extend_from_slice(value.string_bytes(row));
        let blob: StringT = blobs.add_string(&bytes);
        blobs.values_mut::<StringT>()[row] = blob;
    }
    *result = parquet_variant::decode_vector(&blobs, count)?;
    Ok(())
}
