//! The settings of the HTTP file system (`HTTPSettings`).
use roastedduck_ast::SetScope;
use roastedduck_common::{Error, Result};
use roastedduck_function::ExtensionOption;
use roastedduck_types::{LogicalType, Value};

use crate::parameters::headers_of;
use crate::transport::Transports;
use crate::{logging, retry};

/// The value of a setting that must not be `NULL`.
pub(crate) fn required(name: &str, value: &Value) -> Result<()> {
    if value.is_null() {
        return Err(Error::invalid_input(format!(
            "NULL is not a valid option for {name}"
        )));
    }
    Ok(())
}

pub(crate) fn require_global(name: &str, scope: SetScope) -> Result<()> {
    if scope == SetScope::Session {
        return Err(Error::invalid_input(format!("{name} can only be set globally")));
    }
    Ok(())
}

fn number(name: &str, description: &str, default: u64) -> ExtensionOption {
    ExtensionOption::new(name, description, LogicalType::UBIGINT, Value::ubigint(default))
}

fn boolean(name: &str, description: &str, default: bool) -> ExtensionOption {
    ExtensionOption::new(name, description, LogicalType::BOOLEAN, Value::boolean(default))
}

fn text(name: &str, description: &str, default: &str) -> ExtensionOption {
    ExtensionOption::new(name, description, LogicalType::VARCHAR, Value::varchar(default))
}

pub fn options() -> Vec<ExtensionOption> {
    let headers = Value::map(LogicalType::VARCHAR, LogicalType::VARCHAR, Vec::new());
    let default = retry::Policy::default();
    vec![
        number(
            "http_timeout",
            "HTTP timeout read/write/connection/retry (in seconds)",
            30,
        ),
        number("http_retries", "HTTP retries on I/O error", default.retries),
        number("http_retry_wait_ms", "Time between retries", default.wait_ms),
        ExtensionOption::new(
            "http_retry_backoff",
            "Backoff factor for exponentially increasing retry wait time",
            LogicalType::FLOAT,
            Value::float(default.backoff),
        ),
        boolean(
            "http_keep_alive",
            "Keep alive connections. Setting this to false can help when running into connection failures",
            true,
        ),
        ExtensionOption::new(
            "extra_http_headers",
            "Extra HTTP headers added to every request",
            headers.logical_type().clone(),
            headers,
        )
        .on_set(|value, _| {
            required("extra_http_headers", value)?;
            headers_of(value).map(drop)
        })
        .global_by_default(),
        boolean("force_download", "Forces upfront download of file", false),
        number(
            "force_download_threshold",
            "Forces upfront download of files smaller than the given size in bytes",
            0,
        ),
        boolean(
            "auto_fallback_to_full_download",
            "Allows automatically falling back to full file downloads when possible.",
            true,
        ),
        boolean(
            "allow_asterisks_in_http_paths",
            "Allow '*' character in URLs users can query",
            false,
        ),
        boolean(
            "enable_curl_server_cert_verification",
            "Enable server side certificate verification for CURL backend.",
            true,
        )
        .deprecated(),
        boolean(
            "enable_server_cert_verification",
            "Enable server side certificate verification.",
            false,
        ),
        text(
            "ca_cert_file",
            "Path to a custom certificate file for self-signed certificates.",
            "",
        )
        .on_set(|value, _| {
            required("ca_cert_file", value)?;
            let path = value.to_varchar_bytes()?;
            if !path.is_empty() {
                let path = roastedduck_function::file_system::canonicalize_local_path_bytes(&path);
                *value = Value::try_varchar(&path)?;
            }
            Ok(())
        }),
        boolean(
            "unsafe_disable_etag_checks",
            "Disable checks on ETag consistency",
            false,
        )
        .debug(),
        number(
            "hf_max_per_page",
            "Debug option to limit number of items returned in list requests",
            0,
        )
        .debug(),
        text(
            "httpfs_client_implementation",
            "Select which HTTP client implementation is used",
            "default",
        )
        .on_set(set_client)
        .global_by_default(),
        boolean(
            "httpfs_connection_caching",
            "Enable connection caching for HTTP requests",
            true,
        )
        .on_set(|value, scope| {
            require_global("httpfs_connection_caching", scope)?;
            required("httpfs_connection_caching", value)?;
            Transports::current().invalidate();
            Ok(())
        })
        .global_by_default(),
    ]
}

/// There is one client. The setting chooses whose defaults and error texts it has.
fn set_client(value: &mut Value, scope: SetScope) -> Result<()> {
    require_global("httpfs_client_implementation", scope)?;
    required("httpfs_client_implementation", value)?;
    match value.to_varchar()?.as_str() {
        "curl" | "default" => {}
        "httplib" => logging::warn(
            "The 'httplib' client implementation is deprecated and will be removed in a future release; use 'curl' (the default) instead.",
        )?,
        _ => {
            return Err(Error::invalid_input(
                "Unsupported option for httpfs_client_implementation, only `curl`, `httplib` and `default` are currently supported",
            ));
        }
    }
    Transports::current().invalidate();
    Ok(())
}
