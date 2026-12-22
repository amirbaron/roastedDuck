//! The small functions of the extension, and the registration of all.

use roastedduck_catalog::{Catalog, EntryKind, MacroEntry};
use roastedduck_common::{Error, Result};
use roastedduck_function::{
    FunctionState, ScalarFunction, ScalarFunctionSet, Stability, TableFunction, TableFunctionSet,
};
use roastedduck_functions::scalar::executor::{Str, StrOut, binary, ternary};
use roastedduck_quack::{random, uri::QuackUri};
use roastedduck_types::{DataChunk, LogicalType, Value, Vector};

use super::{
    Action, action_function, client_context, client_functions, client_streams, instance, scan, serve,
};
use crate::default_functions::DefaultMacro;

/// `whoami()`: who the node a query runs on is.
const WHOAMI: DefaultMacro = DefaultMacro {
    schema: "main",
    name: "whoami",
    parameters: &[],
    named_parameters: &[],
    body: "SELECT
        NULLIF(current_setting('whoami_name'), '')::VARCHAR     AS name,
        NULLIF(current_setting('whoami_provider'), '')::VARCHAR AS provider,
        NULLIF(current_setting('whoami_hostname'), '')::VARCHAR AS hostname,
        NULLIF(current_setting('whoami_region'), '')::VARCHAR   AS region,
        to_microseconds(epoch_us(current_timestamp) - COALESCE(
          epoch_us(NULLIF(current_setting('whoami_started_at'), '')::TIMESTAMPTZ),
          current_setting('quack_loaded_at_us')::BIGINT
        ))                                                      AS uptime,
        current_timestamp                           AS ts_now,
        json_merge_patch(
          json_object(
            'duckdb_version', version(),
            'platform',       (SELECT platform FROM pragma_platform())
          ),
          COALESCE(TRY_CAST(current_setting('whoami_meta') AS JSON), '{}'::JSON)
        )                                           AS meta",
};

/// The default authentication function: whether the client has the token of the server
/// (`QuackAuthToken`).
fn check_token(input: &DataChunk, _: &mut FunctionState, output: &mut Vector) -> Result<()> {
    ternary::<Str, Str, Str, bool>(input, output, |_connection, client, server, equal| {
        *equal = random::secrets_equal(client, server);
        Ok(true)
    })
}

/// The default authorization function: a client may run what it wants
/// (`QuackDummyAuthorization`).
fn allow_all(input: &DataChunk, _: &mut FunctionState, output: &mut Vector) -> Result<()> {
    binary::<Str, Str, StrOut>(input, output, |_connection, query, out| {
        out.extend_from_slice(query);
        Ok(true)
    })
}

fn uri_parts_type() -> LogicalType {
    LogicalType::struct_type(vec![
        ("host".into(), LogicalType::VARCHAR),
        ("port".into(), LogicalType::USMALLINT),
        ("ipv6".into(), LogicalType::BOOLEAN),
        ("ssl".into(), LogicalType::BOOLEAN),
        ("url".into(), LogicalType::VARCHAR),
    ])
}

/// `quack_uri_parser`, for tests (`QuackUriParser`).
fn parse_uri(input: &DataChunk, _: &mut FunctionState, output: &mut Vector) -> Result<()> {
    let [uri, ssl] = input.columns() else {
        return Err(Error::internal("quack_uri_parser takes two arguments"));
    };
    if !uri.is_constant() || !ssl.is_constant() {
        return Err(Error::invalid_input(
            "quack_uri_parser expects all arguments to be constant",
        ));
    }
    let uri = QuackUri::parse(
        &uri.get_value(0).to_varchar()?,
        ssl.get_value(0).as_bool().unwrap_or(false),
    )?;
    let parts = Value::from_children(
        uri_parts_type(),
        vec![
            Value::varchar(uri.host()),
            Value::usmallint(uri.port()),
            Value::boolean(uri.is_ipv6()),
            Value::boolean(uri.ssl()),
            Value::varchar(uri.http()),
        ],
    );
    *output = Vector::constant(&parts)?;
    Ok(())
}

/// `quack_identify`: sets what `whoami()` says (`QuackIdentifyBind`). DuckDB does so when the
/// call is bound, and it returns no rows.
fn identify_function() -> TableFunction {
    let mut function = action_function(
        "quack_identify",
        Vec::new(),
        || vec![("ok", LogicalType::BOOLEAN)],
        |input| {
            let instance = instance(client_context(input, "quack_identify")?)?;
            for (name, value) in input.named_parameters {
                if value.is_null() {
                    continue;
                }
                let name = format!(
                    "whoami_{}",
                    String::from_utf8_lossy(name.as_bytes()).to_ascii_lowercase()
                );
                let option = instance
                    .extension_option(&name)
                    .ok_or_else(|| Error::internal(format!("Missing extension option {name}")))?;
                instance.set_extension_global(&option, Some(value.clone()));
            }
            Ok(Action(Box::new(|| Ok(Vec::new()))))
        },
    );
    function.named_parameters = ["name", "provider", "hostname", "region", "meta"]
        .map(|name| (name.into(), LogicalType::VARCHAR))
        .into();
    function
}

fn scalar_functions() -> [ScalarFunction; 4] {
    let mut check_token = ScalarFunction::new(
        "quack_check_token",
        vec![LogicalType::VARCHAR; 3],
        LogicalType::BOOLEAN,
        check_token,
    );
    check_token.stability = Stability::Volatile;
    let mut allow_all = ScalarFunction::new(
        "quack_nop_authorization",
        vec![LogicalType::VARCHAR; 2],
        LogicalType::VARCHAR,
        allow_all,
    );
    allow_all.stability = Stability::Volatile;
    let parse_uri = ScalarFunction::new(
        "quack_uri_parser",
        vec![LogicalType::VARCHAR, LogicalType::BOOLEAN],
        uri_parts_type(),
        parse_uri,
    );
    [
        check_token,
        allow_all,
        client_functions::connection_id_function(),
        parse_uri.fallible(),
    ]
}

/// Adds the functions of the extension to the system catalog (`LoadInternal`).
pub(crate) fn register(system: &Catalog) -> Result<()> {
    for function in scalar_functions() {
        let mut set = ScalarFunctionSet::new(function.name.clone());
        set.add(function);
        system.register_scalar_functions(set)?;
    }
    system.register_table_functions(serve::serve_functions())?;
    for function in [
        scan::query_function(),
        scan::query_by_name_function(),
        client_streams::function(),
        client_functions::cancel_function(),
        client_functions::clear_cache_function(),
        serve::stop_function(),
        serve::list_function(),
        serve::generate_keys_function(),
        serve::connections_function(),
        identify_function(),
    ] {
        let mut set = TableFunctionSet::new(function.name.as_ref());
        set.add(function);
        system.register_table_functions(set)?;
    }
    let whoami = crate::system_functions::default_macro_function(&WHOAMI, true)?;
    let mut entry = system.new_entry(WHOAMI.name, EntryKind::TableMacro(MacroEntry::new(vec![whoami])));
    entry.internal = true;
    system.create_entry_committed(&roastedduck_ast::SchemaKey::main(), entry)?;
    Ok(())
}
