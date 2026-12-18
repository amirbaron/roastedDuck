//! Functions in serialized plans (DuckDB's `FunctionSerializer::Serialize`): the
//! function's name, arguments and catalog entry, and its bind data when it can write it.

use roastedduck_common::Result;
use roastedduck_function::{AggregateFunction, FunctionData, ScalarFunction, TableFunction};
use roastedduck_serde::Serializer;
use roastedduck_types::LogicalType;

/// Writes the bind data of a function (`function_data`).
pub(crate) type FunctionDataWriter<'a> = &'a dyn Fn(&mut dyn Serializer) -> Result<()>;

/// The properties of a function call that identify the function.
pub(crate) struct FunctionProperties<'a> {
    pub name: roastedduck_common::ByteString,
    pub arguments: &'a [LogicalType],
    pub named_arguments: &'a [roastedduck_common::ByteString],
    pub original_arguments: &'a [LogicalType],
    pub catalog_name: &'a [u8],
    pub schema_name: &'a [u8],
}

impl FunctionProperties<'_> {
    /// Writes the function, then its bind data with `function_data` (DuckDB's
    /// `HasSerializationCallbacks`: without it, the function is bound again from the
    /// arguments).
    pub(crate) fn serialize(
        &self,
        serializer: &mut dyn Serializer,
        function_data: Option<FunctionDataWriter<'_>>,
    ) -> Result<()> {
        let modern = serializer.should_serialize(roastedduck_serde::StorageVersion::V2_0_0);
        let arguments = if modern && !self.original_arguments.is_empty() {
            self.original_arguments
        } else {
            self.arguments
        };
        if !modern {
            serializer.write_property(500, "name", &self.name)?;
        }
        serializer.write_property(501, "arguments", arguments)?;
        if modern {
            let schema = if self.schema_name.is_empty() {
                Vec::new()
            } else {
                vec![self.schema_name.into()]
            };
            let name = roastedduck_ast::QualifiedName::from_catalog_schema(
                self.catalog_name,
                schema,
                self.name.clone(),
            );
            serializer.write_property(507, "qname", &name)?;
        } else {
            serializer.write_property(502, "original_arguments", self.original_arguments)?;
            serializer.write_optional_with(505, "catalog_name", self.catalog_name.is_empty(), |s| {
                s.write_string_bytes(self.catalog_name);
                Ok(())
            })?;
            serializer.write_optional_with(506, "schema_name", self.schema_name.is_empty(), |s| {
                s.write_string_bytes(self.schema_name);
                Ok(())
            })?;
        }
        serializer.write_property(503, "has_serialize", &function_data.is_some())?;
        if modern {
            let positional = arguments
                .len()
                .checked_sub(self.named_arguments.len())
                .ok_or_else(|| {
                    roastedduck_common::Error::serialization("More named arguments than function arguments")
                })?;
            serializer.write_property(508, "positional_arguments", &(positional as u64))?;
            serializer.write_property_with_default(509, "named_arguments", self.named_arguments)?;
        }
        if let Some(function_data) = function_data {
            serializer.write_object_property(504, "function_data", function_data)?;
        }
        Ok(())
    }
}

/// `FunctionSerializer::Serialize` of a scalar function.
pub(crate) fn serialize_scalar_function(
    serializer: &mut dyn Serializer,
    call: &crate::expression::BoundFunctionExpression,
) -> Result<()> {
    let function = &call.function;
    let bind_info = call.bind_info.as_deref();
    let write = function
        .serialize
        .as_ref()
        .map(|serialize| move |serializer: &mut dyn Serializer| serialize(serializer, bind_info, function));
    let mut arguments = function.arguments.clone();
    if serializer.should_serialize(roastedduck_serde::StorageVersion::V2_0_0)
        && let Some(varargs) = &function.varargs
    {
        arguments.resize(arguments.len().max(call.children.len()), varargs.clone());
    }
    FunctionProperties {
        name: function.name.as_ref().into(),
        arguments: &arguments,
        named_arguments: &call.named_arguments,
        original_arguments: &function.original_arguments,
        catalog_name: &function.catalog_name,
        schema_name: &function.schema_name,
    }
    .serialize(serializer, write.as_ref().map(|write| write as _))
}

/// `FunctionSerializer::Serialize` of a scalar function whose bind data `function_data`
/// writes (a lambda function's, whose lambda roastedduck keeps on the expression).
pub(crate) fn serialize_scalar_function_with(
    serializer: &mut dyn Serializer,
    function: &ScalarFunction,
    function_data: FunctionDataWriter<'_>,
) -> Result<()> {
    FunctionProperties {
        name: function.name.as_ref().into(),
        arguments: &function.arguments,
        named_arguments: &[],
        original_arguments: &function.original_arguments,
        catalog_name: &function.catalog_name,
        schema_name: &function.schema_name,
    }
    .serialize(serializer, Some(function_data))
}

/// `FunctionSerializer::Serialize` of an aggregate function.
pub(crate) fn serialize_aggregate_function(
    serializer: &mut dyn Serializer,
    function: &AggregateFunction,
    bind_info: Option<&dyn FunctionData>,
) -> Result<()> {
    let write = function
        .serialize
        .as_ref()
        .map(|serialize| move |serializer: &mut dyn Serializer| serialize(serializer, bind_info, function));
    FunctionProperties {
        name: function.name.as_ref().into(),
        arguments: &function.arguments,
        named_arguments: &[],
        original_arguments: &function.original_arguments,
        catalog_name: &function.catalog_name,
        schema_name: &function.schema_name,
    }
    .serialize(serializer, write.as_ref().map(|write| write as _))
}

/// `FunctionSerializer::Serialize` of a table function; `function_data` overrides the
/// function's own bind data writer (the table scan's, whose table roastedduck keeps in the
/// `LogicalGet`).
pub(crate) fn serialize_table_function(
    serializer: &mut dyn Serializer,
    function: &TableFunction,
    bind_data: Option<&dyn FunctionData>,
    function_data: Option<FunctionDataWriter<'_>>,
) -> Result<()> {
    let write = function
        .serialize
        .as_ref()
        .map(|serialize| move |serializer: &mut dyn Serializer| serialize(serializer, bind_data, function));
    let properties = FunctionProperties {
        name: function.name.as_ref().into(),
        arguments: &function.arguments,
        named_arguments: &[],
        original_arguments: &[],
        catalog_name: &function.catalog_name,
        schema_name: &function.schema_name,
    };
    match function_data {
        Some(function_data) => properties.serialize(serializer, Some(function_data)),
        None => properties.serialize(serializer, write.as_ref().map(|write| write as _)),
    }
}
