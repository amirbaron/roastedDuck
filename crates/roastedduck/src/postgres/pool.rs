//! Runtime settings and SQL control for PostgreSQL-owned connection pools.
use roastedduck_ast::SetScope;
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::{
    ExtensionOption, FunctionClient, FunctionData, TableFunction, TableFunctionBindInput,
    TableFunctionBindOutput,
};
use roastedduck_postgres::pool::{AcquireMode, Config, Pool};
use roastedduck_types::{DataChunk, LogicalType, Value};
use std::any::Any;
use std::sync::{Arc, Weak};

use super::settings::{flag, text, value};

pub(crate) fn from_client(client: &FunctionClient) -> Result<Config> {
    let mut config = Config::default();
    if let Some(value) = value(client, "pg_pool_acquire_mode") {
        config.acquire_mode = AcquireMode::parse(&value.to_varchar()?)?;
    }
    for (name, target) in [
        ("pg_pool_max_connections", &mut config.max_connections),
        ("pg_pool_wait_timeout_millis", &mut config.wait_timeout_millis),
        ("pg_pool_max_lifetime_millis", &mut config.max_lifetime_millis),
        ("pg_pool_idle_timeout_millis", &mut config.idle_timeout_millis),
    ] {
        if let Some(value) = value(client, name).and_then(|value| value.as_u64()) {
            *target = value;
        }
    }
    let thread_local_cache = flag(
        client,
        "pg_pool_enable_thread_local_cache",
        config.thread_local_cache,
    );
    config.thread_local_cache = thread_local_cache;
    config.reaper = flag(client, "pg_pool_enable_reaper_thread", config.reaper);
    if let Some(query) = text(client, "pg_pool_health_check_query")? {
        config.health_check_query = query;
    }
    Ok(config)
}

/// The descriptions of options that matter when a database is attached say how to change one
/// that is.
fn note(description: &str, option: &str) -> String {
    format!(
        "{description} This option only applies to newly attached Postgres databases, to configure a database that is already attached use \"FROM postgres_configure_pool(catalog_name='my_attached_postgres_db', {option})\""
    )
}

pub(super) fn options() -> Vec<ExtensionOption> {
    let defaults = Config::default();
    let count = |name, description: String, value| {
        ExtensionOption::new(name, description, LogicalType::UBIGINT, Value::ubigint(value))
    };
    let flag = |name, description: String, value| {
        ExtensionOption::new(name, description, LogicalType::BOOLEAN, Value::boolean(value))
    };
    vec![
        count(
            "pg_connection_limit",
            "The maximum amount of concurrent Postgres connections. This option is deprecated, instead use \"SET pg_pool_max_connections = 42\" for newly attached Postgres databases and \"FROM postgres_configure_pool(catalog_name='my_attached_postgres_db', max_connections=42)\" for already attached Postgres databases.".into(),
            defaults.max_connections,
        ),
        flag(
            "pg_connection_cache",
            "Whether or not to use the connection pooling. This option is deprecated, instead to disable the connection pooling use \"SET pg_pool_max_connections=0\" for newly attached Postgres databases and \"FROM postgres_configure_pool(catalog_name='my_attached_postgres_db', max_connections=0)\" for already attached Postgres databases.".into(),
            true,
        ),
        ExtensionOption::new(
            "pg_pool_acquire_mode",
            "How to acquire connections from the pool: 'force' (always connect, ignore pool limit), 'wait' (block until available), 'try' (fail immediately if unavailable) (default: force)",
            LogicalType::VARCHAR,
            Value::varchar(defaults.acquire_mode.name()),
        )
        .global_by_default(),
        count(
            "pg_pool_max_connections",
            note(
                "Maximum number of connections that are allowed to be cached in a connection pool for each attached Postgres database. This number can be temporary exceeded when parallel scans are used.",
                "max_connections=42",
            ),
            defaults.max_connections,
        )
        .global_by_default(),
        count(
            "pg_pool_wait_timeout_millis",
            note(
                "Maximum number of milliseconds to wait when acquiring a connection from a pool where all available connections are already taken.",
                "wait_timeout_millis=60000",
            ),
            defaults.wait_timeout_millis,
        )
        .global_by_default(),
        flag(
            "pg_pool_enable_thread_local_cache",
            note(
                "Whether to enable the connection caching in thread-local cache. Such connections are getting pinned to the threads and are not made available to other threads, while still taking the place in the pool.",
                "enable_thread_local_cache=FALSE",
            ),
            defaults.thread_local_cache,
        )
        .global_by_default(),
        count(
            "pg_pool_max_lifetime_millis",
            note(
                "Maximum number of milliseconds the connection can be kept open. This number is checked when the connection is taken from the pool and returned to the pool. When the connection pool reaper thread is enabled ('pg_pool_enable_reaper_thread' option), then this number is checked in background periodically.",
                "max_lifetime_millis=600000",
            ),
            defaults.max_lifetime_millis,
        )
        .global_by_default(),
        count(
            "pg_pool_idle_timeout_millis",
            note(
                "Maximum number of milliseconds the connection can be kept idle in the pool. This number is checked when the connection is taken from the pool. When the connection pool reaper thread is enabled ('pg_pool_enable_reaper_thread' option), then this number is checked in background periodically.",
                "idle_timeout_millis=300000",
            ),
            defaults.idle_timeout_millis,
        )
        .global_by_default(),
        flag(
            "pg_pool_enable_reaper_thread",
            note(
                "Whether to enable the connection pool reaper thread, that periodically scans the pool to check the 'max_lifetime_millis' and 'idle_timeout_millis' and closes the connection which exceed the specified values. Either 'max_lifetime_millis' or 'idle_timeout_millis' must be set to a non-zero value for this option to be effective.",
                "enable_reaper_thread=TRUE",
            ),
            defaults.reaper,
        )
        .global_by_default(),
        ExtensionOption::new(
            "pg_pool_health_check_query",
            note(
                "The query that is used to check that the connection is healthy. Setting this option to an empty string disables the health check.",
                "health_check_query=SELECT 42",
            ),
            LogicalType::VARCHAR,
            Value::varchar(defaults.health_check_query),
        )
        .global_by_default(),
    ]
}

/// Context-sensitive callbacks that `ExtensionOption`'s value-only callback cannot express.
pub(crate) fn validate_setting(
    client: &FunctionClient,
    name: &[u8],
    new: &Value,
    scope: SetScope,
) -> Result<()> {
    if name.eq_ignore_ascii_case(b"pg_connection_limit") || name.eq_ignore_ascii_case(b"pg_connection_cache")
    {
        if scope == SetScope::Session {
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "{name} can only be set globally"
            )));
        }
    } else if name.eq_ignore_ascii_case(b"pg_pool_acquire_mode") {
        let mode = AcquireMode::parse(&new.to_varchar()?)?;
        if mode != AcquireMode::Force
            && value(client, "pg_pool_max_connections").and_then(|v| v.as_u64()) == Some(0)
        {
            return Err(Error::invalid_input(format!(
                "pg_pool_pool_acquire_mode='{}' requires pg_pool_max_connections > 0 (pooling enabled)",
                mode.name()
            )));
        }
    }
    Ok(())
}

/// The pool limit that one of the two deprecated options stands for.
pub(crate) fn legacy_limit(name: &[u8], value: &Value) -> Option<Value> {
    if name.eq_ignore_ascii_case(b"pg_connection_limit") {
        Some(value.clone())
    } else if name.eq_ignore_ascii_case(b"pg_connection_cache") {
        Some(Value::ubigint(if value.as_bool() == Some(false) {
            0
        } else {
            Config::default().max_connections
        }))
    } else {
        None
    }
}

/// A call of `postgres_configure_pool` with its options that are not NULL (`ConfigurePool`).
#[derive(Debug)]
struct Call {
    instance: Weak<crate::database::DatabaseInstance>,
    options: Vec<(ByteString, Value)>,
}

impl FunctionData for Call {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Call {
    fn get(&self, name: &str) -> Option<&Value> {
        let mut options = self.options.iter();
        options.find(|(option, _)| option == name).map(|(_, value)| value)
    }
    fn number(&self, name: &str) -> Option<u64> {
        self.get(name).and_then(Value::as_u64)
    }
    fn flag(&self, name: &str) -> Option<bool> {
        self.get(name).and_then(Value::as_bool)
    }

    fn configure(&self, pool: &Pool) -> Result<()> {
        if let Some(mode) = self.get("acquire_mode") {
            let mode = AcquireMode::parse(&mode.to_varchar()?)?;
            pool.update(|config| config.acquire_mode = mode);
        }
        if let Some(limit) = self.number("max_connections") {
            pool.set_max_connections(limit);
        }
        if let Some(timeout) = self.number("wait_timeout_millis") {
            pool.update(|config| config.wait_timeout_millis = timeout);
        }
        if let Some(enabled) = self.flag("enable_thread_local_cache") {
            pool.update(|config| config.thread_local_cache = enabled);
        }
        if let Some(timeout) = self.number("max_lifetime_millis") {
            pool.update(|config| config.max_lifetime_millis = timeout);
        }
        if let Some(timeout) = self.number("idle_timeout_millis") {
            pool.update(|config| config.idle_timeout_millis = timeout);
        }
        if let Some(enabled) = self.flag("enable_reaper_thread") {
            pool.set_reaper(enabled)?;
        }
        if let Some(query) = self.get("health_check_query") {
            let query = query.to_varchar()?;
            pool.update(|config| config.health_check_query = query);
        }
        Ok(())
    }
}

const COLUMNS: &[(&str, LogicalType)] = &[
    ("catalog_name", LogicalType::VARCHAR),
    ("acquire_mode", LogicalType::VARCHAR),
    ("available_connections", LogicalType::UBIGINT),
    ("total_connections", LogicalType::UBIGINT),
    ("max_connections", LogicalType::UBIGINT),
    ("wait_timeout_millis", LogicalType::UBIGINT),
    ("cache_hits", LogicalType::UBIGINT),
    ("cache_misses", LogicalType::UBIGINT),
    ("try_failures", LogicalType::UBIGINT),
    ("thread_local_cache_enabled", LogicalType::BOOLEAN),
    ("thread_local_cache_hits", LogicalType::UBIGINT),
    ("thread_local_cache_misses", LogicalType::UBIGINT),
    ("max_lifetime_millis", LogicalType::UBIGINT),
    ("idle_timeout_millis", LogicalType::UBIGINT),
    ("reaper_thread_running", LogicalType::BOOLEAN),
    ("reaper_thread_period_millis", LogicalType::UBIGINT),
    ("health_check_query", LogicalType::VARCHAR),
];

fn row(catalog: &[u8], pool: &Pool) -> Result<[Value; COLUMNS.len()]> {
    let (config, metrics) = pool.snapshot();
    Ok([
        Value::try_varchar(catalog)?,
        Value::varchar(config.acquire_mode.name()),
        Value::ubigint(metrics.available_connections),
        Value::ubigint(metrics.total_connections),
        Value::ubigint(config.max_connections),
        Value::ubigint(config.wait_timeout_millis),
        Value::ubigint(metrics.cache_hits),
        Value::ubigint(metrics.cache_misses),
        Value::ubigint(metrics.try_failures),
        Value::boolean(config.thread_local_cache),
        Value::ubigint(metrics.thread_local_cache_hits),
        Value::ubigint(metrics.thread_local_cache_misses),
        Value::ubigint(config.max_lifetime_millis),
        Value::ubigint(config.idle_timeout_millis),
        Value::boolean(metrics.reaper_running),
        Value::ubigint(config.reaper_period_millis()),
        Value::varchar(config.health_check_query),
    ])
}

fn bind(input: &TableFunctionBindInput<'_>) -> Result<TableFunctionBindOutput> {
    let context = super::context(input)?;
    let options: Vec<_> = input
        .named_parameters
        .iter()
        .filter(|(_, value)| !value.is_null())
        .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
        .collect();
    let call = Call {
        instance: crate::database::instance_state(context)?.instance(),
        options,
    };
    if let Some(mode) = call.get("acquire_mode") {
        AcquireMode::parse(&mode.to_varchar()?)
            .map_err(|error| Error::binder(error.raw_message().into_owned()))?;
    }
    if !call.options.is_empty() && call.get("catalog_name").is_none() {
        return Err(Error::binder(
            "'catalog_name' argument must be specified to change any option value on the connection pool of this catalog",
        ));
    }
    Ok(TableFunctionBindOutput {
        names: COLUMNS.iter().map(|(name, _)| (*name).into()).collect(),
        return_types: COLUMNS.iter().map(|(_, ty)| ty.clone()).collect(),
        bind_data: Some(Arc::new(call)),
    })
}

fn scan(call: &Call, output: &mut DataChunk) -> Result<()> {
    let instance = call
        .instance
        .upgrade()
        .ok_or_else(|| Error::internal("Pool configuration after database shutdown"))?;
    let name = call
        .get("catalog_name")
        .map(Value::to_varchar_bytes)
        .transpose()?;
    let mut databases = instance.databases.postgres();
    databases.retain(|(database, _)| {
        name.as_ref()
            .is_none_or(|name| name.eq_ignore_ascii_case(database))
    });
    if let Some(name) = name
        && databases.is_empty()
    {
        return Err(Error::invalid_input(roastedduck_common::byte_format!(
            "Catalog not found, name: '{name}'"
        )));
    }
    let types: Vec<_> = COLUMNS.iter().map(|(_, ty)| ty.clone()).collect();
    *output = DataChunk::with_types(&types, databases.len().max(1));
    for (index, (name, catalog)) in databases.iter().enumerate() {
        call.configure(&catalog.pool)?;
        for (column, value) in row(name, &catalog.pool)?.iter().enumerate() {
            output.column_mut(column).set_value(index, value)?;
        }
    }
    output.set_len(databases.len());
    Ok(())
}

pub(super) fn function() -> TableFunction {
    let mut function = TableFunction::new("postgres_configure_pool", vec![])
        .with_bind(bind)
        .with_scan(|data, _, state, output| {
            output.set_len(0);
            if state.position == 0 {
                let call = data
                    .and_then(|data| data.as_any().downcast_ref::<Call>())
                    .ok_or_else(|| Error::internal("Missing pool configuration data"))?;
                scan(call, output)?;
                state.position = 1;
            }
            Ok(false)
        });
    function.named_parameters = [
        ("catalog_name", LogicalType::VARCHAR),
        ("acquire_mode", LogicalType::VARCHAR),
        ("max_connections", LogicalType::UBIGINT),
        ("wait_timeout_millis", LogicalType::UBIGINT),
        ("enable_thread_local_cache", LogicalType::BOOLEAN),
        ("max_lifetime_millis", LogicalType::UBIGINT),
        ("idle_timeout_millis", LogicalType::UBIGINT),
        ("enable_reaper_thread", LogicalType::BOOLEAN),
        ("health_check_query", LogicalType::VARCHAR),
    ]
    .into_iter()
    .map(|(name, ty)| (name.into(), ty))
    .collect();
    function
}
