//! The autocomplete extension (DuckDB's `extension/autocomplete`): `sql_auto_complete`
//! suggests how to continue a SQL text from the PEG grammar of DuckDB's SQL dialect and
//! the live catalog, and `check_peg_parser` checks that a text matches that grammar.
//!
//! As in DuckDB 2.0, the grammar, tokenizer and matcher are the parser's
//! (`roastedduck_parser::peg`, `src/parser/peg/autocomplete_core.cpp`); this crate turns
//! the grammar's suggestions into candidates from the live catalog and ranks them
//! ([`autocomplete`]), so suggestions, scores and positions are DuckDB's. `sql_tokenize`
//! and the `duckdb_format_sql` pretty-printer run on the parser's tokenizer too.

mod autocomplete;
mod candidates;

use std::any::Any;
use std::sync::Arc;

use roastedduck_common::{Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_function::{
    BindInput, FunctionData, FunctionState, ScalarFunction, ScalarFunctionSet, TableFunction,
    TableFunctionBindInput, TableFunctionBindOutput, TableFunctionSet,
};
use roastedduck_functions::scalar::executor::{Str, StrOut, unary};
use roastedduck_parser::peg::sql_formatter::{FormatterConfig, KeywordCase, format_sql};
use roastedduck_planner::ClientContext;
use roastedduck_types::{DataChunk, LogicalType, Value, Vector};

use crate::autocomplete::{AutoCompleteParameters, AutoCompleteSuggestion, CompletionSources};

/// The extension's name (`AutocompleteExtension::Name`).
pub const EXTENSION_NAME: &str = "autocomplete";


/// The names of the pragma functions of the database. DuckDB lists them from the
/// catalog; the embedding database provides them.
pub type PragmaNames = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

/// The suggestions of a `sql_auto_complete` call, computed at bind time (DuckDB's
/// `SQLAutoCompleteFunctionData`).
#[derive(Debug)]
struct SqlAutoCompleteFunctionData {
    suggestions: Vec<AutoCompleteSuggestion>,
}

impl FunctionData for SqlAutoCompleteFunctionData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The binder's client context of a table function call.
fn client_context<'a>(input: &TableFunctionBindInput<'a>) -> Result<&'a ClientContext> {
    input
        .binder
        .and_then(|binder| binder.downcast_ref::<ClientContext>())
        .ok_or_else(|| Error::internal("autocomplete function bound without a client context"))
}

/// The SQL text argument; NULL is an error.
fn sql_argument(input: &TableFunctionBindInput<'_>) -> Result<String> {
    let sql = input
        .inputs
        .first()
        .ok_or_else(|| Error::internal("autocomplete function called without arguments"))?;
    if sql.is_null() {
        return Err(Error::binder("sql_auto_complete first parameter cannot be NULL"));
    }
    sql.to_varchar()
}

/// The value of a UBIGINT named parameter.
fn count_parameter(value: &Value) -> usize {
    value
        .as_u64()
        .and_then(|count| usize::try_from(count).ok())
        .unwrap_or(usize::MAX)
}

/// `SQLAutoCompleteBind`: computes the suggestions.
fn sql_auto_complete_bind(
    input: &TableFunctionBindInput<'_>,
    pragma_names: &PragmaNames,
) -> Result<TableFunctionBindOutput> {
    let sql = sql_argument(input)?;
    let mut parameters = AutoCompleteParameters::default();
    for (name, value) in input.named_parameters {
        match name.as_bytes() {
            b"max_suggestion_count" => parameters.max_suggestion_count = count_parameter(value),
            b"max_file_suggestion_count" => parameters.max_file_suggestion_count = count_parameter(value),
            b"max_exact_suggestion_count" => parameters.max_exact_suggestion_count = count_parameter(value),
            _ => return Err(Error::internal("Unsupported parameter for SQL auto complete")),
        }
    }
    let sources = CompletionSources {
        context: client_context(input)?,
        pragma_names: pragma_names.as_ref(),
    };
    let suggestions = autocomplete::generate_suggestions(&sources, &sql, &mut parameters)?;
    Ok(TableFunctionBindOutput {
        return_types: vec![
            LogicalType::VARCHAR,
            LogicalType::INTEGER,
            LogicalType::VARCHAR,
            LogicalType::UBIGINT,
            LogicalType::VARCHAR,
        ],
        names: [
            "suggestion",
            "suggestion_start",
            "suggestion_type",
            "suggestion_score",
            "extra_char",
        ]
        .map(Into::into)
        .to_vec(),
        bind_data: Some(Arc::new(SqlAutoCompleteFunctionData { suggestions })),
    })
}

/// `SQLAutoCompleteFunction`: returns the suggestions, a vector at a time.
fn sql_auto_complete_scan(
    bind_data: Option<&dyn FunctionData>,
    position: &mut u64,
    chunk: &mut DataChunk,
) -> Result<bool> {
    let data = bind_data
        .and_then(|data| data.as_any().downcast_ref::<SqlAutoCompleteFunctionData>())
        .ok_or_else(|| Error::internal("sql_auto_complete without bind data"))?;
    let start = usize::try_from(*position)
        .unwrap_or(usize::MAX)
        .min(data.suggestions.len());
    let end = (start + STANDARD_VECTOR_SIZE).min(data.suggestions.len());
    let types = [
        LogicalType::VARCHAR,
        LogicalType::INTEGER,
        LogicalType::VARCHAR,
        LogicalType::UBIGINT,
        LogicalType::VARCHAR,
    ];
    let mut columns: Vec<Vector> = types
        .into_iter()
        .map(|ty| Vector::flat(ty, (end - start).max(1)))
        .collect();
    for (row, entry) in data.suggestions[start..end].iter().enumerate() {
        let values = [
            Value::try_varchar(&entry.text)?,
            Value::integer(i32::try_from(entry.pos).unwrap_or(i32::MAX)),
            Value::varchar(entry.suggestion_type),
            Value::ubigint(entry.score as u64),
            entry.extra_char.map_or_else(
                || Value::null(LogicalType::VARCHAR),
                |extra_char| Value::varchar(extra_char.to_string()),
            ),
        ];
        for (column, value) in columns.iter_mut().zip(&values) {
            column.set_value(row, value)?;
        }
    }
    *chunk = DataChunk::new(columns, end - start);
    *position = end as u64;
    Ok(end < data.suggestions.len())
}

/// The tokens of a `sql_tokenize` call, computed at bind time (DuckDB's
/// `SQLTokenizeFunctionData`): offset, token type and text.
#[derive(Debug)]
struct SqlTokenizeFunctionData {
    tokens: Vec<(usize, &'static str, String)>,
}

impl FunctionData for SqlTokenizeFunctionData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// `SQLTokenizeBind` (`GenerateTokens`): the tokens of the text, typed by the grammar.
fn sql_tokenize_bind(input: &TableFunctionBindInput<'_>) -> Result<TableFunctionBindOutput> {
    let sql = sql_argument(input)?;
    let tokens = roastedduck_parser::peg::sql_tokenize(&sql, &roastedduck_parser::ParserOptions::default())?;
    Ok(TableFunctionBindOutput {
        return_types: vec![LogicalType::INTEGER, LogicalType::VARCHAR, LogicalType::VARCHAR],
        names: ["start", "token_type", "word"].map(Into::into).to_vec(),
        bind_data: Some(Arc::new(SqlTokenizeFunctionData { tokens })),
    })
}

/// `SQLTokenizeFunction`: returns the tokens, a vector at a time.
fn sql_tokenize_scan(bind_data: Option<&dyn FunctionData>, position: &mut u64, chunk: &mut DataChunk) -> Result<bool> {
    let data = bind_data
        .and_then(|data| data.as_any().downcast_ref::<SqlTokenizeFunctionData>())
        .ok_or_else(|| Error::internal("sql_tokenize without bind data"))?;
    let start = usize::try_from(*position).unwrap_or(usize::MAX).min(data.tokens.len());
    let end = (start + STANDARD_VECTOR_SIZE).min(data.tokens.len());
    let types = [LogicalType::INTEGER, LogicalType::VARCHAR, LogicalType::VARCHAR];
    let mut columns: Vec<Vector> = types
        .into_iter()
        .map(|ty| Vector::flat(ty, (end - start).max(1)))
        .collect();
    for (row, (offset, token_type, word)) in data.tokens[start..end].iter().enumerate() {
        let values = [
            Value::integer(i32::try_from(*offset).unwrap_or(i32::MAX)),
            Value::varchar(*token_type),
            Value::varchar(word.clone()),
        ];
        for (column, value) in columns.iter_mut().zip(&values) {
            column.set_value(row, value)?;
        }
    }
    *chunk = DataChunk::new(columns, end - start);
    *position = end as u64;
    Ok(end < data.tokens.len())
}

/// `CheckPEGParserBind`: an error unless the 2.0 grammar matches every token of the text
/// (the matcher of the parser's PEG port, `roastedduck_parser::peg`).
fn check_peg_parser_bind(input: &TableFunctionBindInput<'_>) -> Result<TableFunctionBindOutput> {
    let sql = sql_argument(input)?;
    roastedduck_parser::peg::check_peg_parser(&sql, &roastedduck_parser::ParserOptions::default())?;
    Ok(TableFunctionBindOutput {
        return_types: vec![LogicalType::BOOLEAN],
        names: vec!["success".to_owned().into()],
        bind_data: None,
    })
}

/// The table functions of the extension (`LoadInternal`): `sql_auto_complete`,
/// `check_peg_parser` and `sql_tokenize` (DuckDB 2.0 dropped `enable_peg_parser` / `disable_peg_parser`: the
/// PEG parser is the parser).
pub fn autocomplete_table_functions(pragma_names: PragmaNames) -> Vec<TableFunctionSet> {
    let mut auto_complete = TableFunction::new("sql_auto_complete", vec![LogicalType::VARCHAR])
        .with_bind(move |input| sql_auto_complete_bind(input, &pragma_names))
        .with_scan(|bind_data, _, state, chunk| {
            sql_auto_complete_scan(bind_data, &mut state.position, chunk)
        });
    auto_complete.named_parameters = [
        "max_suggestion_count",
        "max_file_suggestion_count",
        "max_exact_suggestion_count",
    ]
    .map(|name| (name.to_owned(), LogicalType::UBIGINT))
    .to_vec();
    let check_peg_parser = TableFunction::new("check_peg_parser", vec![LogicalType::VARCHAR])
        .with_bind(check_peg_parser_bind)
        .with_scan(|_, _, _, chunk| {
            chunk.set_len(0);
            Ok(false)
        });
    let sql_tokenize = TableFunction::new("sql_tokenize", vec![LogicalType::VARCHAR])
        .with_bind(sql_tokenize_bind)
        .with_scan(|bind_data, _, state, chunk| sql_tokenize_scan(bind_data, &mut state.position, chunk));
    [auto_complete, check_peg_parser, sql_tokenize]
    .into_iter()
    .map(|function| {
        let mut set = TableFunctionSet::new(Arc::clone(&function.name));
        set.add(function);
        set
    })
    .collect()
}

/// The bind data of `duckdb_format_sql` (`FormatSQLBindData`).
#[derive(Debug)]
struct FormatSqlBindData {
    config: FormatterConfig,
}

impl FunctionData for FormatSqlBindData {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn equals(&self, other: &dyn FunctionData) -> bool {
        other
            .as_any()
            .downcast_ref::<Self>()
            .is_some_and(|other| other.config == self.config)
    }
}

/// `std::stoull` of a config value: leading whitespace, an optional sign and digits;
/// text without digits is an error, as the C++ exception is.
fn parse_config_size(text: &str) -> Result<usize> {
    let trimmed = text.trim_start();
    let (negative, unsigned) = match trimmed.as_bytes().first() {
        Some(b'-') => (true, &trimmed[1..]),
        Some(b'+') => (false, &trimmed[1..]),
        _ => (false, trimmed),
    };
    let digits = unsigned.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return Err(Error::invalid_input("stoull"));
    }
    let value: u64 = unsigned[..digits]
        .parse()
        .map_err(|_| Error::out_of_range("stoull"))?;
    let value = if negative { value.wrapping_neg() } else { value };
    Ok(usize::try_from(value).unwrap_or(usize::MAX))
}

/// `ParseFormatterConfig`: the `MAP(VARCHAR, VARCHAR)` config argument; the keys are
/// `indent_size`, `inline_threshold` and `keyword_case`.
fn parse_formatter_config(map: &Value) -> Result<FormatterConfig> {
    let mut config = FormatterConfig::default();
    if map.is_null() {
        return Ok(config);
    }
    for pair in map.children().unwrap_or_default() {
        let entry = pair.children().unwrap_or_default();
        let (Some(key), Some(value)) = (entry.first(), entry.get(1)) else {
            continue;
        };
        let key = key.to_varchar()?.to_ascii_lowercase();
        let value = value.to_varchar()?;
        match key.as_str() {
            "indent_size" => config.indent_size = parse_config_size(&value)?,
            "inline_threshold" => config.inline_threshold = parse_config_size(&value)?,
            "keyword_case" => {
                config.keyword_case = match value.to_ascii_lowercase().as_str() {
                    "upper" => KeywordCase::Upper,
                    "lower" => KeywordCase::Lower,
                    "preserve" => KeywordCase::Preserve,
                    _ => {
                        return Err(Error::invalid_input(format!(
                            "duckdb_format_sql: keyword_case must be 'upper', 'lower', or 'preserve'; got '{value}'"
                        )));
                    }
                };
            }
            _ => {
                return Err(Error::invalid_input(format!(
                    "duckdb_format_sql: unknown config key '{key}'"
                )));
            }
        }
    }
    Ok(config)
}

/// `FormatSQLBind`: the config argument must be a constant (`GetConstant(1)`).
fn format_sql_bind(input: &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> {
    let mut config = FormatterConfig::default();
    if input.argument_types.len() >= 2 {
        let Some(Some(map)) = input.constants.get(1) else {
            return Err(Error::binder(
                "The config argument in function duckdb_format_sql must be a constant expression",
            ));
        };
        config = parse_formatter_config(map)?;
    }
    Ok(Some(Arc::new(FormatSqlBindData { config })))
}

/// `FormatSQLExecute`.
fn format_sql_execute(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let config = state
        .bind_data
        .as_deref()
        .and_then(|data| data.as_any().downcast_ref::<FormatSqlBindData>())
        .map_or_else(FormatterConfig::default, |data| data.config);
    unary::<Str, StrOut>(args, result, |sql, out| {
        out.extend_from_slice(format_sql(&String::from_utf8_lossy(sql), &config).as_bytes());
        Ok(true)
    })
}

/// The scalar functions of the extension (`LoadInternal`): `duckdb_format_sql(sql)` and
/// `duckdb_format_sql(sql, config)`.
pub fn autocomplete_scalar_functions() -> Vec<ScalarFunctionSet> {
    let mut set = ScalarFunctionSet::new("duckdb_format_sql");
    let config_type = LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR);
    for arguments in [vec![LogicalType::VARCHAR], vec![LogicalType::VARCHAR, config_type]] {
        let mut function = ScalarFunction::new(
            "duckdb_format_sql",
            arguments,
            LogicalType::VARCHAR,
            format_sql_execute,
        );
        function.bind = Some(Arc::new(|_, input| format_sql_bind(input)));
        set.functions.push(function);
    }
    vec![set]
}
