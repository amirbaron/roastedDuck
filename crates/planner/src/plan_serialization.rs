//! Binary logical plans. DuckDB writes a root object and nullable child objects.
//! Restoring a plan needs the connection's casts and, for catalog functions, its
//! binder. Keep this state local to the read, including across nested objects.

mod copy;
mod expression;
mod functions;
mod operator;
mod scan;

use roastedduck_ast::QualifiedName;
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::cast::CastFunctionSet;
use roastedduck_serde::{Deserializer, OptionalIdx, binary::BinaryDeserializer};
use roastedduck_types::LogicalType;

use crate::{ExpressionType, LogicalKind, LogicalOperator};

type Input<'a> = &'a mut (dyn Deserializer + 'a);

/// Decode one logical plan from the planner's internal binary stream.
/// Do not ignore unknown fields or trailing bytes: losing a predicate or
/// projection here would change the statement being verified.
pub fn deserialize_plan(bytes: &[u8], casts: &CastFunctionSet) -> Result<LogicalOperator> {
    PlanReader {
        casts,
        context: None,
        parameters: std::cell::RefCell::default(),
    }
    .read(bytes)
}

type Parameters = roastedduck_common::CaseInsensitiveMap<crate::expression::SharedParameterData, ByteString>;

/// Restores the plan itself. A successful check always replaces the input
/// tree with newly decoded operators and re-bound function implementations.
pub fn verify_serialization(
    context: &crate::ClientContext,
    plan: &mut LogicalOperator,
    parameters: Option<&mut Parameters>,
) -> Result<()> {
    let Some(compatibility) = &context.config.verify_serializer else {
        return Ok(());
    };
    if plan.unserializable_operator().is_some() {
        return Ok(());
    }
    let options = roastedduck_serde::SerializationOptions {
        compatibility: compatibility.clone(),
        ..Default::default()
    };
    let bytes = match roastedduck_serde::binary::BinarySerializer::serialize(plan, options) {
        Ok(bytes) => bytes,
        // The reference planner allows a writer to decline serialization
        // (e.g. CSVReaderSerialize and JSONScan). A missing Rust reader
        // for a plan we did write must still fail verification.
        Err(error) if error.kind() == roastedduck_common::ErrorKind::NotImplemented => return Ok(()),
        Err(error) => return Err(error),
    };
    let reader = PlanReader {
        casts: &context.casts,
        context: Some(context),
        parameters: std::cell::RefCell::default(),
    };
    let decoded = reader.read(&bytes)?;
    if let Some(parameters) = parameters {
        *parameters = reader.parameters.into_inner();
    }
    *plan = decoded;
    Ok(())
}

struct PlanReader<'a> {
    casts: &'a CastFunctionSet,
    context: Option<&'a crate::ClientContext>,
    parameters: std::cell::RefCell<Parameters>,
}

struct FunctionHeader {
    name: QualifiedName,
    arguments: Vec<LogicalType>,
    names: Vec<ByteString>,
    has_data: bool,
}

impl FunctionHeader {
    fn read(d: Input<'_>) -> Result<Self> {
        let legacy: ByteString = d.read_property_with_default(500, "name")?;
        let arguments: Vec<LogicalType> = d.read_property(501, "arguments")?;
        let original: Vec<LogicalType> = d.read_property_with_default(502, "original_arguments")?;
        let catalog: ByteString = d.read_property_with_default(505, "catalog_name")?;
        let schema: ByteString = d.read_property_with_default(506, "schema_name")?;
        let name = d.read_property_with_explicit_default(
            507,
            "qname",
            QualifiedName::from_parts(catalog, &roastedduck_ast::SchemaKey::new(schema), legacy),
        )?;
        let arguments = if original.is_empty() { arguments } else { original };
        let has_data = d.read_property(503, "has_serialize")?;
        let positional =
            d.read_property_with_explicit_default(508, "positional_arguments", arguments.len() as u64)?;
        let names: Vec<ByteString> = d.read_property_with_default(509, "named_arguments")?;
        if positional.checked_add(names.len() as u64) != Some(arguments.len() as u64) {
            return Err(Error::serialization(
                "Inconsistent serialized function argument counts",
            ));
        }
        Ok(Self {
            name,
            arguments,
            names,
            has_data,
        })
    }

    fn entry(
        &self,
        context: &crate::ClientContext,
        kind: roastedduck_catalog::CatalogType,
    ) -> Result<crate::context::EntryLookup> {
        let catalog = self.name.catalog();
        let catalog = if catalog.is_empty() {
            b"system".as_slice()
        } else {
            catalog.as_bytes()
        };
        let mut schema = self.name.schema_key();
        if schema.is_empty() {
            schema = roastedduck_ast::SchemaKey::main();
        }
        context
            .get_entry(catalog, &schema, kind, self.name.name(), true)?
            .ok_or_else(|| {
                Error::serialization(roastedduck_common::byte_format!(
                    "Missing serialized function {}",
                    self.name.name()
                ))
            })
    }
}

impl PlanReader<'_> {
    fn read(&self, bytes: &[u8]) -> Result<LogicalOperator> {
        let mut stream = BinaryDeserializer::new(bytes);
        stream.begin()?;
        let mut plan = self.operator(&mut stream)?;
        stream.end()?;
        if stream.position() != bytes.len() {
            return Err(Error::serialization("Trailing bytes after logical plan"));
        }
        plan.resolve_operator_types()?;
        Ok(plan)
    }
}
fn object<T>(input: Input<'_>, read: impl FnOnce(Input<'_>) -> Result<T>) -> Result<T> {
    roastedduck_common::stack::grow(|| {
        input.on_object_begin()?;
        let value = read(input)?;
        input.on_object_end()?;
        Ok(value)
    })
}

fn pointer<T>(input: Input<'_>, read: impl FnOnce(Input<'_>) -> Result<T>) -> Result<T> {
    if !input.on_nullable_begin()? {
        return Err(Error::serialization("Unexpected NULL object in logical plan"));
    }
    let result = object(input, read)?;
    input.on_nullable_end()?;
    Ok(result)
}

fn optional<T>(
    input: Input<'_>,
    id: u16,
    name: &'static str,
    read: impl FnOnce(Input<'_>) -> Result<T>,
) -> Result<Option<T>> {
    let present = input.on_optional_property_begin(id, name)?;
    let value = if present { Some(read(input)?) } else { None };
    input.on_optional_property_end(present)?;
    Ok(value)
}

fn list<T>(input: Input<'_>, mut read: impl FnMut(Input<'_>) -> Result<T>) -> Result<Vec<T>> {
    let mut values = Vec::new();
    input.read_list(|d, _| {
        values.push(read(d)?);
        Ok(())
    })?;
    Ok(values)
}

fn items<T>(
    input: Input<'_>,
    id: u16,
    name: &'static str,
    read: impl FnMut(Input<'_>) -> Result<T>,
) -> Result<Vec<T>> {
    Ok(optional(input, id, name, |d| list(d, read))?.unwrap_or_default())
}
