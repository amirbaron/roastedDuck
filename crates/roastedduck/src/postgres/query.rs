//! `postgres_query` and `postgres_execute`, which run what the user has written
//! (`postgres_query.cpp`).
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::{
    BindReuse, StatementReturnType, TableFunction, TableFunctionBindInput, TableFunctionBindOutput,
};
use roastedduck_postgres::types::{self, PostgresType, TypeName};
use roastedduck_postgres::{Column, parameters};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};
use std::sync::Arc;

use super::scan::{self, Main, QueryOptions, ScanColumn, ScanData, Source};
use super::settings::{self, QueryMode};

fn named<'a>(input: &TableFunctionBindInput<'a>, name: &str) -> Option<&'a Value> {
    input
        .named_parameters
        .iter()
        .find(|(parameter, _)| parameter.eq_ignore_ascii_case(name.as_bytes()))
        .map(|(_, value)| value)
}

fn flag(input: &TableFunctionBindInput<'_>, name: &str, default: bool) -> bool {
    named(input, name).and_then(Value::as_bool).unwrap_or(default)
}

/// The query without the semicolons behind it, so that it can be part of another one.
fn without_semicolons(sql: &str) -> &str {
    // `StringUtil::RTrim` also takes a zero byte for space.
    sql.trim_end_matches(|c: char| c == ';' || c == '\0' || c == '\x0b' || c.is_ascii_whitespace())
}

fn parameter_values(input: &TableFunctionBindInput<'_>) -> Result<Vec<Value>> {
    let Some(values) = named(input, "params") else {
        return Ok(Vec::new());
    };
    if values.is_null() {
        return Err(Error::binder("Parameters to postgres_query cannot be NULL"));
    }
    if !matches!(
        values.logical_type().id(),
        LogicalTypeId::Struct | LogicalTypeId::Tuple
    ) {
        return Err(Error::binder("Query parameters must be specified in a STRUCT"));
    }
    Ok(values.children().unwrap_or_default().to_vec())
}

fn preliminary_queries(input: &TableFunctionBindInput<'_>) -> Result<Vec<String>> {
    let Some(queries) = named(input, "preliminary_queries") else {
        return Ok(Vec::new());
    };
    if queries.is_null() {
        return Err(Error::binder(
            "Specified preliminary queries LIST must be not NULL",
        ));
    }
    queries
        .children()
        .ok_or_else(|| Error::binder("Preliminary queries must be specified in a LIST"))?
        .iter()
        .map(|query| {
            if query.is_null() {
                return Err(Error::binder("All preliminary queries must be not NULL"));
            }
            query.to_varchar()
        })
        .collect()
}

fn pinned_connection(input: &TableFunctionBindInput<'_>) -> Result<Option<u64>> {
    let Some(id) = named(input, "connection") else {
        return Ok(None);
    };
    let id = id
        .as_u64()
        .ok_or_else(|| Error::binder("Specified connection must be not null"))?;
    Ok((id > 0).then_some(id))
}

/// How the rows are asked for (`ResolveQueryMode`).
fn query_mode(
    input: &TableFunctionBindInput<'_>,
    client: &roastedduck_function::FunctionClient,
    has_parameters: bool,
) -> Result<QueryMode> {
    if let Some(mode) = named(input, "query_mode").filter(|mode| !mode.is_null()) {
        let mode = QueryMode::parse(mode)?;
        if mode != QueryMode::Auto {
            return Ok(mode);
        }
    }
    Ok(match QueryMode::of(client)? {
        QueryMode::Auto if settings::flag(client, "pg_use_text_protocol", false) => QueryMode::PlainQueryText,
        QueryMode::Auto if has_parameters => QueryMode::PlainQueryBinary,
        mode => mode,
    })
}

fn bind(input: &TableFunctionBindInput<'_>) -> Result<TableFunctionBindOutput> {
    let [name, sql] = input.inputs else {
        return Err(Error::internal("postgres_query takes two arguments"));
    };
    if name.is_null() || sql.is_null() {
        return Err(Error::binder("Parameters to postgres_query cannot be NULL"));
    }
    let context = super::context(input)?;
    let client = &context.function_client;
    let database = name.to_varchar_bytes()?;
    let catalog = super::find(context, &database)?;
    let sql = without_semicolons(&sql.to_varchar()?).to_owned();
    let values = parameter_values(input)?;
    let mut options = QueryOptions {
        outside_transaction: !flag(input, "use_transaction", true),
        preliminary: preliminary_queries(input)?,
        pinned: pinned_connection(input)?,
        clear_cache: flag(input, "clear_catalog_cache", false),
        modifies_database: named(input, "modifies_database").and_then(Value::as_bool),
        ..QueryOptions::default()
    };
    let main = Main::of(&catalog, client, &options)?;
    let connection = main.connection()?;
    let mut result = Vec::new();
    if flag(input, "prepare", true) {
        let (prepared, description) = connection.prepare(&sql)?;
        options.prepared = Some(Arc::new(prepared));
        let expected = description.parameters.len();
        if expected != values.len() {
            return Err(Error::binder(format!(
                "Incorrect number of parameters specified, expected: {expected}, actual: {}",
                values.len()
            )));
        }
        options.parameters = description
            .parameters
            .iter()
            .zip(&values)
            .map(|(oid, value)| parameters::encode(*oid, value))
            .collect::<Result<_>>()?;
        result = description.columns;
    } else if !values.is_empty() {
        return Err(Error::binder(
            "query parameters cannot be used with 'prepare=FALSE'",
        ));
    }
    options.is_command = result.is_empty();
    let columns = if options.is_command {
        options.return_type = if flag(input, "suppress_dml_output", false) {
            StatementReturnType::Nothing
        } else if flag(input, "return_changed_rows", false) {
            StatementReturnType::ChangedRows
        } else {
            StatementReturnType::QueryResult
        };
        vec![ScanColumn {
            name: "rowcount".into(),
            logical_type: LogicalType::BIGINT,
            postgres: PostgresType::default(),
            is_text: false,
        }]
    } else {
        let options = settings::type_options(client);
        result
            .iter()
            .map(|column| scan_column(column, options, catalog.version.redshift()))
            .collect::<Result<_>>()?
    };
    let mut names: Vec<ByteString> = columns.iter().map(|column| column.name.as_str().into()).collect();
    roastedduck_planner::deduplicate_columns(&mut names);
    let mut renamed = false;
    let mut columns = columns;
    for (column, name) in columns.iter_mut().zip(&names) {
        let name = name
            .to_str()
            .map_err(|_| Error::internal("a column name that is no text"))?;
        renamed |= column.name != name;
        name.clone_into(&mut column.name);
    }
    let return_types = columns.iter().map(|column| column.logical_type.clone()).collect();
    let mode = query_mode(input, client, !values.is_empty())?;
    let source = Source::Query {
        database,
        sql,
        renamed,
    };
    let mut data = ScanData::new(catalog.clone(), client.clone(), source, columns, mode, 0, false);
    data.options = options;
    Ok(TableFunctionBindOutput {
        return_types,
        names,
        bind_data: Some(Arc::new(data)),
    })
}

/// A column of the result, whose type is known by its number only.
fn scan_column(column: &Column, options: types::TypeOptions, redshift: bool) -> Result<ScanColumn> {
    let ty = TypeName {
        name: types::oid_to_name(column.oid, redshift).into(),
        schema: String::new(),
        modifier: i64::from(column.modifier),
        dimensions: 0,
        redshift,
    };
    let (logical_type, mut postgres) = types::logical_type(&ty, options, &|_, _| Ok(None))?;
    postgres.oid = column.oid;
    Ok(ScanColumn {
        name: column.name.clone(),
        logical_type,
        postgres,
        is_text: false,
    })
}

fn function(name: &str) -> TableFunction {
    let mut function = scan::function(name, vec![LogicalType::VARCHAR; 2]).with_bind(bind);
    function.bind_reuse = BindReuse::Always;
    function.named_parameters = [
        ("use_transaction", LogicalType::BOOLEAN),
        ("params", LogicalType::ANY),
        ("suppress_dml_output", LogicalType::BOOLEAN),
        ("prepare", LogicalType::BOOLEAN),
        ("query_mode", LogicalType::VARCHAR),
        ("connection", LogicalType::UBIGINT),
        ("preliminary_queries", LogicalType::list(LogicalType::VARCHAR)),
        ("clear_catalog_cache", LogicalType::BOOLEAN),
        ("return_changed_rows", LogicalType::BOOLEAN),
        ("modifies_database", LogicalType::BOOLEAN),
    ]
    .into_iter()
    .map(|(name, ty)| (name.into(), ty))
    .collect();
    function
}

pub(super) fn query_function() -> TableFunction {
    let mut function = function("postgres_query");
    function.static_explain = Some(Arc::new(|data| {
        let Some(data) = ScanData::of(data) else {
            return Vec::new();
        };
        let mut attributes = Vec::new();
        if !data.options.preliminary.is_empty() {
            let queries = data.options.preliminary.join("\n");
            attributes.push(("Preliminary Queries".into(), queries.into()));
        }
        if let Source::Query { sql, .. } = &data.source {
            attributes.push(("SQL".into(), sql.as_str().into()));
        }
        attributes
    }));
    function
}

pub(super) fn execute_function() -> TableFunction {
    let mut function = function("postgres_execute");
    function
        .named_parameters
        .retain(|(name, _)| name != "suppress_dml_output");
    function
}
