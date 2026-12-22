//! `query(sql)` and `query_table(tables[, by_name])` (DuckDB's
//! `function/table/query_function.cpp`): calls replaced by the subquery they describe.

use roastedduck_ast::{QualifiedName, QualifiedNameToStringMode};
use roastedduck_common::{ByteString, Error, Result, byte_format};
use roastedduck_function::{
    TableFunction, TableFunctionBindInput, TableFunctionReplacement, TableFunctionSet,
};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

/// Whether `input` is a file path or URL rather than a table name: it has a path separator
/// outside of quotes.
fn is_file_path(input: &[u8]) -> bool {
    let mut quoted = false;
    input.iter().any(|&byte| {
        quoted ^= byte == b'"';
        !quoted && matches!(byte, b'/' | b'\\')
    })
}

/// The argument as a table reference: a file path becomes a string literal, as in
/// `FROM 'file.parquet'`.
fn table_reference(input: &Value) -> Result<ByteString> {
    let text = input.to_varchar_bytes()?;
    if is_file_path(&text) {
        return Ok(Value::try_varchar(&text)?.to_sql_string());
    }
    let name = QualifiedName::try_parse(&text).map_err(Error::parser)?;
    Ok(name.to_sql(QualifiedNameToStringMode::HideDefaultSchema))
}

/// `UnionTablesQuery`: `FROM t1 UNION ALL [BY NAME] FROM t2 ...`.
fn union_tables_query(inputs: &[Value]) -> Result<ByteString> {
    if inputs.iter().any(Value::is_null) {
        return Err(Error::binder("Cannot use NULL as function argument"));
    }
    let by_name = match inputs {
        [_, flag] if flag.logical_type().id() == LogicalTypeId::Boolean && flag.as_bool() == Some(true) => {
            "BY NAME "
        }
        _ => "",
    };
    let first = &inputs[0];
    if first.logical_type().id() == LogicalTypeId::Varchar {
        return Ok(byte_format!("FROM {}", table_reference(first)?));
    }
    if first.logical_type() == &LogicalType::list(LogicalType::VARCHAR) {
        let children = first.children().unwrap_or_default();
        let Some((head, rest)) = children.split_first() else {
            return Err(Error::invalid_input("Input list is empty"));
        };
        if children.iter().any(Value::is_null) {
            return Err(Error::binder("Cannot use NULL as function argument"));
        }
        let mut result = byte_format!("FROM {}", table_reference(head)?);
        for child in rest {
            result.push_bytes(byte_format!(
                " UNION ALL {by_name}FROM {}",
                table_reference(child)?
            ));
        }
        return Ok(result);
    }
    Err(Error::invalid_input(
        "Expected a table or a list with tables as input",
    ))
}

/// `query`.
pub fn query_functions() -> TableFunctionSet {
    let mut function = TableFunction::new("query", vec![LogicalType::VARCHAR]);
    function.bind_replace = Some(std::sync::Arc::new(|input: &TableFunctionBindInput<'_>| {
        // `QueryBindReplace` (2.0.1): a NULL query is a binder error, not the text "NULL"
        if input.inputs.first().is_some_and(Value::is_null) {
            return Err(Error::binder("Cannot use NULL as function argument"));
        }
        let query = input
            .inputs
            .first()
            .map(Value::to_varchar_bytes)
            .transpose()?
            .unwrap_or_default();
        Ok(Some(TableFunctionReplacement {
            query,
            error: "Expected a single SELECT statement".to_owned(),
        }))
    }));
    let mut set = TableFunctionSet::new("query");
    set.add(function);
    set
}

/// `query_table`.
pub fn query_table_functions() -> TableFunctionSet {
    let mut set = TableFunctionSet::new("query_table");
    for arguments in [
        vec![LogicalType::VARCHAR],
        vec![LogicalType::list(LogicalType::VARCHAR)],
        vec![LogicalType::list(LogicalType::VARCHAR), LogicalType::BOOLEAN],
        vec![LogicalType::VARCHAR, LogicalType::BOOLEAN],
    ] {
        let mut function = TableFunction::new("query_table", arguments);
        function.bind_replace = Some(std::sync::Arc::new(|input: &TableFunctionBindInput<'_>| {
            Ok(Some(TableFunctionReplacement {
                query: union_tables_query(input.inputs)?,
                error: "Expected a table or a list with tables as input".to_owned(),
            }))
        }));
        set.add(function);
    }
    set
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(input: &str) -> String {
        match table_reference(&Value::varchar(input)) {
            Ok(reference) => String::from_utf8_lossy(reference.as_bytes()).into_owned(),
            Err(error) => error.to_string(),
        }
    }

    #[test]
    fn qualified_names_are_requoted() {
        assert_eq!(reference("tbl"), "tbl");
        assert_eq!(reference("main.tbl"), "tbl");
        assert_eq!(reference("s.\"my table\""), "s.\"my table\"");
        assert_eq!(reference("\"a/b\".t"), "\"a/b\".t");
        assert!(reference("").contains("Zero-length identifier in qualified name! (input: )"));
    }

    #[test]
    fn paths_are_string_literals() {
        assert_eq!(reference("dir/it's.parquet"), "'dir/it''s.parquet'");
        assert_eq!(reference("s3://bucket/a.b.parquet"), "'s3://bucket/a.b.parquet'");
    }
}
