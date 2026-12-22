//! The `aws` extension: secrets with the credentials of AWS, and what SQL can do with them.
//! The calls to AWS and the search for credentials are in the crate `roastedduck_aws`.
use std::sync::Arc;

use roastedduck_catalog::Catalog;
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::logging::{LogLevel, LogScope};
use roastedduck_function::{ExtensionOption, TableFunction, TableFunctionSet};
use roastedduck_types::{LogicalType, Value};

mod arguments;
mod bucket_metadata;
mod buckets;
mod client;
mod cloudformation;
mod default_secrets;
mod identity;
mod resources;
mod secret;
mod sql;
mod storage;
mod system_tables;
mod table_buckets;

pub(crate) use default_secrets::DefaultSecrets;
pub(crate) use resources::types as resource_types;
pub(crate) use secret::{create as create_secret, without_credentials};
pub(crate) use storage::{ArnTarget, PublishedExtension, StorageType, arn_target, postgres_attach};

const NETWORK_SETTING: &str = "aws_network_calls_via_duckdb";
const DEFAULT_CREDENTIALS_SETTING: &str = "aws_default_credentials";

pub(crate) fn options() -> [ExtensionOption; 2] {
    [
        ExtensionOption::new(
            NETWORK_SETTING,
            "Route all AWS SDK network calls through DuckDB's HTTP layer (httpfs transport) instead of the AWS SDK's own HTTP client. On native it avoids statically linking libcurl and patching its CA-certificate path; defaults to false. Always on under WebAssembly, where it defaults to true.",
            LogicalType::BOOLEAN,
            Value::boolean(false),
        )
        .global_by_default(),
        ExtensionOption::new(
            DEFAULT_CREDENTIALS_SETTING,
            "Use the credentials the default AWS credential chain finds when no secret matches",
            LogicalType::BOOLEAN,
            Value::boolean(true),
        ),
    ]
}

/// The value of a setting for the running statement.
fn setting(name: &str) -> Option<Value> {
    let settings = roastedduck_function::file_system::opener()?.settings()?;
    settings
        .current_setting(name)
        .ok()
        .filter(|value| !value.is_null())
}

/// Writes to the log of the running statement.
fn log(level: LogLevel, message: impl FnOnce() -> String) -> Result<()> {
    let logger = roastedduck_function::file_system::opener().and_then(|client| client.logger());
    match logger {
        Some(logger) if logger.should_log(LogScope::Connection, "", level) => {
            logger.write_log(LogScope::Connection, "", level, &message())
        }
        _ => Ok(()),
    }
}

/// 12 random hexadecimal digits.
fn random_digits() -> Result<String> {
    let mut random = [0; 6];
    roastedduck_crypto::generate_random_data(&mut random)?;
    Ok(random.map(|byte| format!("{byte:02x}")).concat())
}

fn single(function: TableFunction) -> TableFunctionSet {
    let mut set = TableFunctionSet::new(Arc::clone(&function.name));
    set.add(function);
    set
}

pub(crate) fn register(system: &Catalog) -> Result<()> {
    system.register_scalar_functions(cloudformation::session_id_function())?;
    system.register_scalar_functions(resources::expired_function())?;
    let functions = cloudformation::functions()
        .into_iter()
        .chain(buckets::functions())
        .chain(bucket_metadata::functions())
        .chain(table_buckets::functions())
        .chain(system_tables::functions())
        .chain(resources::functions());
    for set in functions {
        system.register_table_functions(set)?;
    }
    system.register_table_functions(removed_function())
}

/// `load_aws_credentials`, which says what replaces it.
fn removed_function() -> TableFunctionSet {
    let mut set = TableFunctionSet::new("load_aws_credentials");
    for arguments in [Vec::new(), vec![LogicalType::VARCHAR]] {
        let mut function = TableFunction::new("load_aws_credentials", arguments).with_bind(|_| {
            Err(Error::new(
                ErrorKind::InvalidInput,
                "load_aws_credentials is no longer supported. Configure AWS credentials with `CREATE SECRET cfg (TYPE S3, PROVIDER credential_chain)`. To use a named profile, add `CHAIN 'config', PROFILE 'profile_name'`. See https://duckdb.org/docs/current/core_extensions/aws.",
            ))
        });
        function.named_parameters = vec![
            ("set_region".into(), LogicalType::BOOLEAN),
            ("redact_secret".into(), LogicalType::BOOLEAN),
        ];
        set.add(function);
    }
    set
}
