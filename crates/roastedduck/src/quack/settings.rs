//! The settings of the quack extension.

use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_function::{ExtensionOption, ExtensionOptionSet, FunctionClient};
use roastedduck_quack::message::MAX_HEARTBEAT_TIMEOUT_SECONDS;
use roastedduck_types::Value;

use crate::database::DatabaseInstance;

/// A setting that is a number, with the value it has without one.
#[derive(Clone, Copy, Debug)]
pub(super) struct Number {
    name: &'static str,
    default: u64,
    description: &'static str,
    /// Whether it concerns the server, and so holds for every connection.
    global: bool,
}

const fn global(name: &'static str, default: u64, description: &'static str) -> Number {
    Number {
        name,
        default,
        description,
        global: true,
    }
}

const fn session(name: &'static str, default: u64, description: &'static str) -> Number {
    Number {
        name,
        default,
        description,
        global: false,
    }
}

pub(super) const PREPARE_INLINE_ROWS: Number = global(
    "quack_prepare_inline_rows",
    24576,
    "Rows returned inline in the PREPARE response before the remainder is left to FETCH; drains whole batches, so it may overshoot to a batch boundary",
);
pub(super) const FETCH_READ_AHEAD: Number = session(
    "quack_fetch_read_ahead",
    0,
    "FETCH requests kept in flight ahead of the scan (0 = number of async threads)",
);
pub(super) const DEBUG_FETCH_DELAY: Number = session(
    "quack_debug_fetch_delay_ms",
    0,
    "DEBUG SETTING: max random delay in ms before a FETCH response is published, stressing out-of-order batch arrival",
);
pub(super) const DEBUG_EMIT_DELAY: Number = session(
    "quack_debug_emit_delay_ms",
    0,
    "DEBUG SETTING: max random delay in ms before the fetch collector publishes a batch, stressing out-of-order emission",
);
pub(super) const TARGET_BATCH_BYTES: Number = session(
    "quack_target_batch_bytes",
    32 << 20,
    "Target in-memory size of one rebalanced batch (one wire message payload); batches are cut when they reach this size",
);
pub(super) const REBALANCE_BUFFER_BYTES: Number = session(
    "quack_rebalance_buffer_bytes",
    0,
    "Pending (unstamped) bytes the batch rebalancer buffers before gating non-minimum producers (0 = automatic, memory-manager governed)",
);
pub(super) const DEBUG_DUPLICATE_SENDS: Number = session(
    "quack_debug_duplicate_sends",
    0,
    "DEBUG SETTING: send every SEND_DATA batch two times, imitating a transport retry; the receiver must drop the duplicate",
);
pub(super) const DEBUG_DROP_BATCH: Number = session(
    "quack_debug_drop_batch",
    0,
    "DEBUG SETTING: do not send the SEND_DATA batch with this dense index (0 = off); the terminal message must then fail the statement instead of inserting less data",
);
pub(super) const DEBUG_SEND_DELAY: Number = session(
    "quack_debug_send_delay_ms",
    0,
    "DEBUG SETTING: max random delay in ms before a SEND_DATA request goes out, stressing out-of-order batch arrival on the server",
);
const SERVER_STREAM_BUFFER_BYTES: Number = global(
    "quack_server_stream_buffer_bytes",
    256 << 20,
    "Server-side per-stream byte budget, at most a quarter of memory_limit: FETCH counts serialized payload bytes, INSERT counts decoded chunk allocations; 0 disables the limit",
);
pub(super) const SERVER_MAX_CONNECTIONS: Number = global(
    "quack_server_max_connections",
    1024,
    "Maximum concurrent connections the RPC server accepts; beyond this new connections are refused",
);
pub(super) const SERVER_KEEP_ALIVE_TIMEOUT: Number = global(
    "quack_server_keep_alive_timeout",
    300,
    "Seconds an idle keep-alive connection is kept open by the RPC server",
);
pub(super) const CACHE_MAX_ROWS: Number = global(
    "quack_cache_max_rows",
    100_000,
    "Maximum rows the server retains in the result cache (0 = unlimited)",
);
pub(super) const RESULT_TTL: Number = global(
    "quack_result_ttl",
    3600,
    "Seconds an idle cached result is kept before it is dropped (0 = never)",
);

const NUMBERS: [Number; 14] = [
    PREPARE_INLINE_ROWS,
    FETCH_READ_AHEAD,
    DEBUG_FETCH_DELAY,
    DEBUG_EMIT_DELAY,
    TARGET_BATCH_BYTES,
    REBALANCE_BUFFER_BYTES,
    DEBUG_DUPLICATE_SENDS,
    DEBUG_DROP_BATCH,
    DEBUG_SEND_DELAY,
    SERVER_STREAM_BUFFER_BYTES,
    SERVER_MAX_CONNECTIONS,
    SERVER_KEEP_ALIVE_TIMEOUT,
    CACHE_MAX_ROWS,
    RESULT_TTL,
];

pub(super) const AUTHENTICATION_FUNCTION: &str = "quack_authentication_function";
pub(super) const AUTHORIZATION_FUNCTION: &str = "quack_authorization_function";
pub(super) const DEFAULT_CLIENT_ID: &str = "quack_default_client_id";
pub(super) const DEFAULT_HEARTBEAT_TIMEOUT: &str = "quack_default_heartbeat_timeout";
pub(super) const ENABLE_RECONNECTS: &str = "quack_enable_reconnects";

/// `QuackClient::ValidateHeartbeatTimeout`.
pub(super) fn check_heartbeat_timeout(seconds: u64) -> Result<u64> {
    match seconds {
        0 => Err(Error::invalid_input(
            "heartbeat_timeout must be greater than zero",
        )),
        1..=MAX_HEARTBEAT_TIMEOUT_SECONDS => Ok(seconds),
        _ => Err(Error::invalid_input("heartbeat_timeout is too large")),
    }
}

/// The options the extension adds when it is loaded.
pub(crate) fn options() -> Result<Vec<ExtensionOption>> {
    let option = |name: &str, description: &str, default_value: Value, global_by_default: bool| {
        let input_type = default_value.logical_type().clone();
        ExtensionOption {
            name: name.to_owned(),
            description: description.to_owned(),
            input_type,
            default_value,
            set_function: None,
            global_by_default,
        }
    };
    let client_id = match std::env::var("QUACK_CLIENT_ID") {
        Ok(client_id) => client_id,
        Err(_) => crate::extension_repositories::uuid_text()?,
    };
    let mut heartbeat = option(
        DEFAULT_HEARTBEAT_TIMEOUT,
        "Heartbeat lease timeout in seconds requested by clients when ATTACH / quack_query omit heartbeat_timeout",
        Value::ubigint(60),
        false,
    );
    let check: ExtensionOptionSet = Arc::new(|value| match value.as_u64() {
        Some(seconds) => check_heartbeat_timeout(seconds).map(drop),
        None => Err(Error::invalid_input("heartbeat_timeout cannot be null")),
    });
    heartbeat.set_function = Some(check);
    let mut options = vec![
        option(
            AUTHENTICATION_FUNCTION,
            "Name of a callback function for authentication",
            Value::varchar("quack_check_token"),
            true,
        ),
        option(
            AUTHORIZATION_FUNCTION,
            "Name of a callback function for authorization",
            Value::varchar("quack_nop_authorization"),
            true,
        ),
        option(
            DEFAULT_CLIENT_ID,
            "client_id used when ATTACH / quack_query omit one; precomputed at load from $QUACK_CLIENT_ID (empty opts out) or a random per-instance id. Set to '' to opt out.",
            Value::varchar(client_id),
            true,
        ),
        heartbeat,
        option(
            ENABLE_RECONNECTS,
            "Enable reconnect support (clients acknowledge results, the server caches the last result until acknowledged)",
            Value::boolean(false),
            true,
        ),
        option(
            "quack_loaded_at_us",
            "Epoch microseconds at extension load",
            Value::bigint(crate::logging::now_micros()),
            false,
        ),
    ];
    options.extend(NUMBERS.map(|number| {
        option(
            number.name,
            number.description,
            Value::ubigint(number.default),
            number.global,
        )
    }));
    // `whoami()` reads these. They are global because a query sent to this node runs in a new
    // session.
    options.extend(
        [
            ("whoami_name", "Human-readable name for this node", ""),
            (
                "whoami_provider",
                "Deployment provider (ec2, docker, local, ...)",
                "",
            ),
            ("whoami_hostname", "Network hostname / public address", ""),
            ("whoami_region", "Deployment region", ""),
            ("whoami_started_at", "Node start time (ISO-8601 TIMESTAMP)", ""),
            ("whoami_meta", "Provider-specific metadata as JSON", "{}"),
        ]
        .map(|(name, description, default)| option(name, description, Value::varchar(default), false)),
    );
    Ok(options)
}

impl Number {
    fn of(self, value: Option<&Value>) -> u64 {
        value.and_then(Value::as_u64).unwrap_or(self.default)
    }

    /// The value for a client: its own or else the global one.
    pub(super) fn for_client(self, client: &FunctionClient) -> u64 {
        self.of(client_setting(client, self.name).as_ref())
    }

    /// The value for the whole database.
    pub(super) fn for_database(self, instance: &DatabaseInstance) -> u64 {
        self.of(instance.extension_global(self.name).as_ref())
    }

    /// As [`Number::for_database`], where no value means no limit.
    pub(super) fn limit_for_database(self, instance: &DatabaseInstance) -> Option<u64> {
        instance
            .extension_global(self.name)
            .and_then(|value| value.as_u64())
            .filter(|&limit| limit > 0)
    }
}

/// The value of `setting` for the client whose query the thread works on.
pub(super) fn client_number(setting: Number) -> u64 {
    roastedduck_function::file_system::opener().map_or(setting.default, |client| setting.for_client(&client))
}

/// The value of the setting `name` for a client.
pub(super) fn client_setting(client: &FunctionClient, name: &str) -> Option<Value> {
    client
        .settings()
        .and_then(|settings| settings.current_setting(name).ok())
        .filter(|value| !value.is_null())
}

/// The value of the setting `name`, a number of threads, for a client; at least 1.
pub(super) fn client_count(client: &FunctionClient, name: &str) -> usize {
    client_setting(client, name)
        .and_then(|value| value.as_i64())
        .and_then(|count| usize::try_from(count).ok())
        .unwrap_or(1)
        .max(1)
}

/// The value of a text setting for the whole database.
pub(super) fn database_text(instance: &DatabaseInstance, name: &str) -> Result<String> {
    instance
        .extension_global(name)
        .map(|value| value.to_varchar())
        .transpose()?
        .filter(|text| !text.is_empty())
        .ok_or_else(|| Error::invalid_input(format!("{name} is not set")))
}

pub(super) fn reconnects_enabled(instance: &DatabaseInstance) -> bool {
    instance
        .extension_global(ENABLE_RECONNECTS)
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

/// The bytes one stream may buffer, for rows a client reads or for rows it sends: at most a
/// quarter of the memory of a query, and 0 for no limit (`QuackServerStreamBufferBytes`).
pub(super) fn stream_buffer_bytes(instance: &DatabaseInstance) -> u64 {
    let bytes = SERVER_STREAM_BUFFER_BYTES.for_database(instance);
    match instance.env.buffer_manager.query_max_memory() / 4 {
        0 => bytes,
        cap => bytes.min(cap),
    }
}
