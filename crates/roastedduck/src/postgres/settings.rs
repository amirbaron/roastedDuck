//! The options `pg_*` and what they mean for a query (`postgres_extension.cpp`).
use roastedduck_common::{Error, Result};
use roastedduck_function::{ExtensionOption, FunctionClient};
use roastedduck_postgres::types::TypeOptions;
use roastedduck_types::{LogicalType, Value};

use super::pool;

use super::attach::TextMode;
use super::version::Version;

/// How rows are asked for (`PostgresQueryMode`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum QueryMode {
    #[default]
    Auto,
    CopyBinary,
    PlainQueryBinary,
    PlainQueryText,
}

impl QueryMode {
    pub fn parse(value: &Value) -> Result<Self> {
        if value.is_null() {
            return Err(Error::invalid_input("Invalid NULL query mode specified"));
        }
        match value.to_varchar()?.to_ascii_uppercase().as_str() {
            "AUTO" => Ok(Self::Auto),
            "COPY_BINARY" => Ok(Self::CopyBinary),
            "PLAIN_QUERY_BINARY" => Ok(Self::PlainQueryBinary),
            "PLAIN_QUERY_TEXT" => Ok(Self::PlainQueryText),
            _ => Err(Error::invalid_input(
                "Invalid query mode specified, must be on of: 'AUTO', 'COPY_BINARY', 'PLAIN_QUERY_BINARY', 'PLAIN_QUERY_TEXT'",
            )),
        }
    }

    pub fn of(client: &FunctionClient) -> Result<Self> {
        value(client, "pg_query_mode").map_or(Ok(Self::Auto), |mode| Self::parse(&mode))
    }

    /// Whether the server shall send text (`PostgresCatalog::UseTextProtocol`).
    pub fn is_text(self, mode: TextMode, version: Version, client: &FunctionClient) -> bool {
        match self {
            Self::CopyBinary | Self::PlainQueryBinary => false,
            Self::PlainQueryText => true,
            Self::Auto => match mode {
                TextMode::Text => true,
                TextMode::Binary => false,
                TextMode::Auto => flag(client, "pg_use_text_protocol", false) || version.redshift(),
            },
        }
    }
}

pub(super) fn value(client: &FunctionClient, name: &str) -> Option<Value> {
    client.settings()?.current_setting(name).ok()
}

pub(super) fn flag(client: &FunctionClient, name: &str, default: bool) -> bool {
    value(client, name)
        .and_then(|value| value.as_bool())
        .unwrap_or(default)
}

pub(super) fn text(client: &FunctionClient, name: &str) -> Result<Option<String>> {
    value(client, name)
        .filter(|value| !value.is_null())
        .map(|value| value.to_varchar())
        .transpose()
}

pub(super) fn type_options(client: &FunctionClient) -> TypeOptions {
    TypeOptions {
        array_as_varchar: flag(client, "pg_array_as_varchar", false),
        numeric_as_varchar: flag(client, "pg_numeric_as_varchar", false),
        numeric_nan_as_null: flag(client, "pg_numeric_nan_as_null", true),
    }
}

/// Whether the catalog is read from the views of the SQL standard.
pub(super) fn standard_catalog(client: &FunctionClient) -> bool {
    flag(client, "pg_use_information_schema_introspection", false)
}

/// The settings that the cached entries of a catalog depend on.
pub(crate) fn clears_cache(name: &[u8]) -> bool {
    [
        "pg_array_as_varchar",
        "pg_numeric_as_varchar",
        "pg_numeric_nan_as_null",
        "pg_use_information_schema_introspection",
        "pg_staleness_query_enabled",
        "pg_staleness_query",
    ]
    .iter()
    .any(|option| name.eq_ignore_ascii_case(option.as_bytes()))
}

pub(crate) fn options() -> Vec<ExtensionOption> {
    let flag = |name, description, default| {
        ExtensionOption::new(name, description, LogicalType::BOOLEAN, Value::boolean(default))
    };
    let unset = |name, description, ty| {
        ExtensionOption::new(name, description, ty, Value::null(LogicalType::SQLNULL))
    };
    let mut options = vec![
        ExtensionOption::new(
            "pg_query_mode",
            "Query mode, one of: 'AUTO', 'COPY_BINARY', 'PLAIN_QUERY_BINARY', 'PLAIN_QUERY_TEXT'",
            LogicalType::VARCHAR,
            Value::varchar("AUTO"),
        )
        .on_set(|value, _| QueryMode::parse(value).map(drop)),
        flag("pg_use_binary_copy", "Whether or not to use BINARY copy to read data", true),
        flag("pg_use_ctid_scan", "Whether or not to parallelize scanning using table ctids", true),
        ExtensionOption::new(
            "pg_pages_per_task",
            "The amount of pages per task",
            LogicalType::UBIGINT,
            Value::ubigint(super::scan::DEFAULT_PAGES_PER_TASK),
        ),
        flag(
            "pg_array_as_varchar",
            "Read Postgres arrays as varchar - enables reading mixed dimensional arrays",
            false,
        ),
        flag(
            "pg_numeric_as_varchar",
            "Read Postgres numerics without precision and scale or precision > 38 as varchar instead of double",
            false,
        ),
        flag(
            "pg_numeric_nan_as_null",
            "Read Postgres numeric NaN value as NULL instead of throwing an error",
            true,
        ),
        flag(
            "pg_enable_remote_pushdown",
            "Whether or not to push down whole queries into Postgres for newly attached databases",
            true,
        ),
        flag("pg_enable_filter_pushdown", "Whether or not to use filter pushdown", true),
        unset(
            "pg_null_byte_replacement",
            "When writing NULL bytes to Postgres, replace them with the given character",
            LogicalType::VARCHAR,
        )
        .on_set(|value, _| {
            if value.as_bytes().is_some_and(|bytes| bytes.contains(&0)) {
                return Err(Error::binder(
                    "NULL byte replacement string cannot contain NULL values",
                ));
            }
            Ok(())
        }),
        flag(
            "pg_debug_show_queries",
            "DEBUG SETTING: print all queries sent to Postgres to stdout",
            false,
        )
        .on_set(|value, _| {
            roastedduck_postgres::debug::set_enabled(value.as_bool().unwrap_or(false));
            Ok(())
        }),
        unset(
            "pg_oauth_token",
            "OAuth bearer token for PostgreSQL OAUTHBEARER authentication. Takes priority over the PGOAUTHTOKEN environment variable",
            LogicalType::VARCHAR,
        ),
        flag(
            "pg_use_text_protocol",
            "Whether or not to use TEXT protocol to read data. This is slower, but provides better compatibility with non-Postgres systems",
            false,
        ),
        flag(
            "pg_use_information_schema_introspection",
            "Use SQL-standard information_schema views for ATTACH-time schema discovery instead of pg_catalog.For compatibility with pg protocol compatible databases like spanner, cockroach, redshift, ...",
            false,
        ),
        flag(
            "pg_staleness_query_enabled",
            "Whether or not the table catalog cache checks Postgres for external DDL changes before serving a cache hit. Defaults to the opposite of pg_use_information_schema_introspection when not explicitly set (off for pg protocol compatible databases that may not support the underlying query, on for Postgres).",
            false,
        )
        .global_by_default(),
        unset(
            "pg_staleness_query",
            "Custom query used in place of the default table staleness query when pg_staleness_query_enabled resolves to true. Must contain a ${SCHEMA} placeholder and return at least 3 columns (identity, name, revision marker). Empty (default) uses the built-in pg_class/xmin query.",
            LogicalType::VARCHAR,
        )
        .global_by_default(),
        unset(
            "pg_statement_timeout_millis",
            "Postgres statement timeout in milliseconds to set on scan connections",
            LogicalType::UINTEGER,
        ),
        unset(
            "pg_idle_in_transaction_timeout_millis",
            "Postgres idle in transaction timeout in milliseconds to set on scan connections",
            LogicalType::UINTEGER,
        ),
    ];
    options.extend(pool::options());
    options
}
