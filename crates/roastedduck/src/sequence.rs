//! `nextval` and `currval` (DuckDB's `function/scalar/sequence/nextval.cpp`): the
//! sequence is looked up when the call is bound, through the binder's client context.

use std::any::Any;
use std::sync::{Arc, Weak};

use roastedduck_catalog::{CatalogType, EntryKind, SequenceEntry};
use roastedduck_common::{Error, Result};
use roastedduck_function::{
    BindInput, FunctionData, FunctionState, ScalarFunction, ScalarFunctionSet, Stability,
};
use roastedduck_planner::ClientContext;
use roastedduck_types::{DataChunk, LogicalType, Vector};

/// The sequence a call uses (`NextvalBindData`).
#[derive(Debug)]
struct SequenceBindData {
    name: roastedduck_common::ByteString,
    schema: roastedduck_ast::SchemaKey,
    sequence: SequenceEntry,
    /// The catalog of the sequence; taking a value writes to its database.
    catalog: Option<Arc<roastedduck_catalog::Catalog>>,
    /// Whether the call takes values (`nextval`), which modifies the sequence's database
    /// (`NextValModifiedDatabases`).
    modifies: bool,
    /// The transaction the call runs in; it logs the sequence's state at commit.
    transaction: Weak<roastedduck_storage::Transaction>,
    /// The sequence's definition when the call was bound (`create_info`), which a
    /// serialized plan holds.
    create_info: roastedduck_ast::CreateInfo,
    /// Whether an exhausted sequence may park its counter outside its range
    /// (`SequenceCatalogEntry::GetExhaustedCounter`): temporary sequences and those of a
    /// database stored with v2.0.0 or later.
    exhausted_counter: bool,
}

impl FunctionData for SequenceBindData {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn modified_database(&self) -> Option<roastedduck_common::ByteString> {
        self.catalog
            .as_ref()
            .filter(|_| self.modifies)
            .map(|catalog| (&*catalog.name()).into())
    }
}

/// A name a string argument gives: the catalog, the schema and the entry name.
pub(crate) type ParsedName = (
    roastedduck_common::ByteString,
    roastedduck_ast::SchemaKey,
    roastedduck_common::ByteString,
);

/// `QualifiedName::Parse`: the dot-separated parts of `input` (`ParseComponents`: only whole
/// parts can be double-quoted), as the catalog, the schema and the name
/// (`QualifiedName::FromPath`: a deeper path names a nested schema). Each part is one name,
/// whatever bytes it holds.
pub(crate) fn parse_qualified_name(input: &str) -> Result<ParsedName> {
    let components = roastedduck_ast::QualifiedName::parse_components(input.as_bytes()).map_err(Error::parser)?;
    Ok(qualified_parts(components))
}

/// `QualifiedName::TryParse`: [`parse_qualified_name`], refusing empty parts.
pub(crate) fn try_parse_qualified_name(input: &str) -> Result<ParsedName> {
    let components = roastedduck_ast::QualifiedName::parse_components(input.as_bytes()).map_err(Error::parser)?;
    if components.is_empty() || components.iter().any(|component| component.is_empty()) {
        return Err(Error::parser(format!(
            "Zero-length identifier in qualified name! (input: {input})"
        )));
    }
    Ok(qualified_parts(components))
}

fn qualified_parts(components: Vec<roastedduck_common::ByteString>) -> ParsedName {
    roastedduck_ast::QualifiedName::from_path(components).into_parts_or(
        roastedduck_common::ByteString::new(),
        roastedduck_ast::SchemaKey::default(),
        roastedduck_common::ByteString::new(),
    )
}

/// `NextValBind`: the sequence named by the constant argument (`input.GetConstant(0)`).
fn bind_sequence(
    function: &str,
    input: &BindInput<'_>,
    modifies: bool,
) -> Result<Option<Arc<dyn FunctionData>>> {
    if input.argument_types.first().map(LogicalType::id)
        == Some(roastedduck_types::LogicalTypeId::Unknown)
    {
        return Err(roastedduck_planner::expression_binder::parameter_not_resolved());
    }
    let Some(Some(name)) = input.constants.first() else {
        return Err(Error::binder(format!(
            "The \"sequence_name\" argument in function \"{function}\" must be a constant expression"
        )));
    };
    if name.is_null() {
        return Ok(None);
    }
    let context = input
        .binder
        .and_then(|client| client.downcast_ref::<ClientContext>())
        .ok_or_else(|| Error::internal("nextval bound without a client context"))?;
    // `BindSequence`: `QualifiedName::TryParse`, then `BindTableName`.
    let (catalog, schema, name) = try_parse_qualified_name(&name.to_varchar()?)?;
    let (catalog, schema) = context.bind_schema_or_catalog(&catalog, &schema)?;
    let found = context
        .get_entry(&catalog, &schema, CatalogType::Sequence, &name, false)?
        .ok_or_else(|| Error::internal("sequence lookup"))?;
    let EntryKind::Sequence(sequence) = &found.entry.kind else {
        return Err(Error::internal("sequence lookup found another entry"));
    };
    let create_info = roastedduck_catalog::checkpoint::sequence_create_info(
        &found.catalog,
        &found.schema,
        &found.entry,
        sequence,
    );
    let catalog = context.catalog(&found.catalog).cloned();
    let exhausted_counter = found.entry.temporary
        || !catalog
            .as_ref()
            .and_then(|catalog| catalog.storage_version())
            .is_some_and(|version| version < roastedduck_serde::StorageVersion::V2_0_0);
    Ok(Some(Arc::new(SequenceBindData {
        name: found.entry.name().to_owned(),
        schema: found.schema,
        sequence: sequence.clone(),
        catalog,
        modifies,
        transaction: Arc::downgrade(&context.transaction),
        create_info,
        exhausted_counter,
    })))
}

/// `nextval.cpp`'s `Serialize`: the sequence's definition.
fn serialize_sequence(
    serializer: &mut dyn roastedduck_serde::Serializer,
    bind_data: Option<&dyn FunctionData>,
    _: &ScalarFunction,
) -> Result<()> {
    let create_info = bind_data
        .and_then(|data| data.as_any().downcast_ref::<SequenceBindData>())
        .map(|data| &data.create_info);
    serializer.write_property_with_default(100, "sequence_create_info", &create_info)
}

/// The value of one row: `None` for a NULL argument (`setval`).
type SequenceOperation = fn(&SequenceBindData, &DataChunk, usize) -> Result<Option<i64>>;

/// `NextValFunction`: one sequence value per row.
fn sequence_kernel(
    args: &DataChunk,
    state: &FunctionState,
    result: &mut Vector,
    next: SequenceOperation,
    logged: bool,
) -> Result<()> {
    let count = args.len();
    let Some(data) = state
        .bind_data
        .as_ref()
        .and_then(|data| data.as_any().downcast_ref::<SequenceBindData>())
    else {
        *result = Vector::constant_null(LogicalType::BIGINT);
        return Ok(());
    };
    let mut values = Vector::flat(LogicalType::BIGINT, count.max(1));
    for row in 0..count {
        match next(data, args, row)? {
            Some(value) => values.values_mut::<i64>()[row] = value,
            None => values.set_null(row),
        }
    }
    if logged
        && count > 0
        && let Some(transaction) = data.transaction.upgrade()
    {
        // `DuckTransaction::PushSequenceUsage`; the sequence's database is modified.
        if let Some(catalog) = &data.catalog {
            transaction.modify_database(catalog.name(), catalog.wal(), catalog.locks(), true, false)?;
        }
        let state = data.sequence.data();
        transaction.push_sequence_usage(
            data.sequence.key(),
            &data.schema,
            &data.name,
            state.usage_count,
            state.counter,
            state.last_value,
        );
    }
    *result = values;
    Ok(())
}

/// `setval`'s row: `SetValValueOperator` with the value and `is_called` (default true) of
/// the row; NULL if either is NULL.
fn set_value(data: &SequenceBindData, args: &DataChunk, row: usize) -> Result<Option<i64>> {
    let Some(value) = args.column(1).unified::<i64>().get(row) else {
        return Ok(None);
    };
    let is_called = if args.column_count() == 3 {
        match args.column(2).unified::<bool>().get(row) {
            Some(is_called) => is_called,
            None => return Ok(None),
        }
    } else {
        true
    };
    data.sequence
        .set_value(&data.name, value, is_called, data.exhausted_counter)
        .map(Some)
}

/// `nextval`, `currval` and `setval` (`NextvalFun`, `CurrvalFun`, `SetvalFun`).
pub(crate) fn sequence_functions() -> Vec<ScalarFunctionSet> {
    let make = |name: &'static str, arguments: Vec<LogicalType>, next: SequenceOperation, logged: bool| {
        let mut function = ScalarFunction::new(
            name,
            arguments,
            LogicalType::BIGINT,
            move |args: &DataChunk, state: &mut FunctionState, result: &mut Vector| {
                sequence_kernel(args, state, result, next, logged)
            },
        )
        .with_bind(move |_, input| bind_sequence(name, input, logged));
        function.stability = Stability::Volatile;
        function.null_handling = roastedduck_function::NullHandling::Special;
        function.serialize = Some(Arc::new(serialize_sequence));
        // A sequence can run out of values (`SetFallible`).
        function.set_fallible();
        function
    };
    let single = |name: &'static str, function: ScalarFunction| {
        let mut set = ScalarFunctionSet::new(name);
        set.add(function);
        set
    };
    let mut setval = ScalarFunctionSet::new("setval");
    setval.add(make(
        "setval",
        vec![LogicalType::VARCHAR, LogicalType::BIGINT],
        set_value,
        true,
    ));
    setval.add(make(
        "setval",
        vec![LogicalType::VARCHAR, LogicalType::BIGINT, LogicalType::BOOLEAN],
        set_value,
        true,
    ));
    vec![
        single(
            "nextval",
            make(
                "nextval",
                vec![LogicalType::VARCHAR],
                |data, _, _| data.sequence.next_value(&data.name, data.exhausted_counter).map(Some),
                true,
            ),
        ),
        single(
            "currval",
            make(
                "currval",
                vec![LogicalType::VARCHAR],
                |data, _, _| data.sequence.current_value().map(Some),
                false,
            ),
        ),
        setval,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualified_names_split_on_unquoted_dots() {
        let name = |catalog: &str, schema: &[&str], name: &str| {
            (
                roastedduck_common::ByteString::from(catalog),
                roastedduck_ast::SchemaKey::from_path(schema),
                roastedduck_common::ByteString::from(name),
            )
        };
        assert_eq!(
            parse_qualified_name("a.\"b.c\".d").unwrap(),
            name("a", &["b.c"], "d")
        );
        assert_eq!(parse_qualified_name("s.seq").unwrap(), name("", &["s"], "seq"));
        assert_eq!(
            parse_qualified_name("a.b.c.d").unwrap(),
            name("a", &["b", "c"], "d")
        );
        // A NUL is part of a name: it never separates schemas.
        assert_eq!(parse_qualified_name("a\0b.t").unwrap(), name("", &["a\0b"], "t"));
        assert!(try_parse_qualified_name("a..d").is_err());
    }
}
