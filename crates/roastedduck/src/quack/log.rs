//! The `Quack` log type: a row for every message that a server answers or a client sends
//! (`QuackLogType`).

use roastedduck_common::Error;
use roastedduck_function::logging::{LogLevel, LogTypeInfo};
use roastedduck_quack::message::MessageType;
use roastedduck_types::{LogicalType, Value};

pub(super) const NAME: &str = "Quack";
pub(super) const LEVEL: LogLevel = LogLevel::Debug;

/// The bytes a logged connection id is cut to. The server logs the id of a request before it
/// checks it, and an unknown one can have any size.
const MAX_CONNECTION_ID_BYTES: usize = 64;

/// What one row tells about a message and its answer.
#[derive(Debug)]
pub(super) struct Record<'a> {
    pub message_type: MessageType,
    pub connection_id: &'a str,
    pub client_id_hash: &'a str,
    pub client_query_id: Option<u64>,
    pub query: &'a [u8],
    /// The server a client talks to; empty on the server.
    pub server: &'a str,
    pub duration_ms: i64,
    pub response_type: MessageType,
    pub error: Option<&'a Error>,
    /// The address a server's client talks from; empty on the client.
    pub client_address: &'a str,
}

fn columns() -> Vec<(roastedduck_common::ByteString, LogicalType)> {
    [
        ("message_type", LogicalType::VARCHAR),
        ("quack_connection_id", LogicalType::VARCHAR),
        ("client_id_hash", LogicalType::VARCHAR),
        ("client_query_id", LogicalType::UBIGINT),
        ("query", LogicalType::VARCHAR),
        ("server", LogicalType::VARCHAR),
        ("duration_ms", LogicalType::BIGINT),
        ("response_type", LogicalType::VARCHAR),
        ("error", LogicalType::VARCHAR),
        ("client_address", LogicalType::VARCHAR),
    ]
    .map(|(name, ty)| (name.into(), ty))
    .into()
}

pub(crate) fn log_type() -> LogTypeInfo {
    LogTypeInfo {
        name: NAME.into(),
        level: LEVEL,
        structured_type: Some(LogicalType::struct_type(columns())),
    }
}

/// `text` as a value that is always valid text: a peer decides what is in it.
fn text(text: &[u8]) -> Value {
    if text.is_empty() {
        return Value::null(LogicalType::VARCHAR);
    }
    Value::varchar(String::from_utf8_lossy(text).replace('\0', "\\0"))
}

fn connection_id(id: &str) -> Value {
    if id.len() <= MAX_CONNECTION_ID_BYTES {
        return text(id.as_bytes());
    }
    let start = String::from_utf8_lossy(&id.as_bytes()[..MAX_CONNECTION_ID_BYTES]).replace('\0', "\\0");
    Value::varchar(format!("{start}...({} bytes)", id.len()))
}

impl Record<'_> {
    /// The row as the text loggers take (`QuackLogType::ConstructLogMessage`).
    pub(super) fn message(&self) -> roastedduck_common::Result<roastedduck_common::ByteString> {
        let error = self
            .error
            .map_or_else(|| text(b""), |error| text(&error.to_bytes()));
        Value::from_children(
            LogicalType::struct_type(columns()),
            vec![
                Value::varchar(self.message_type.to_string()),
                connection_id(self.connection_id),
                text(self.client_id_hash.as_bytes()),
                self.client_query_id
                    .map_or_else(|| Value::null(LogicalType::UBIGINT), Value::ubigint),
                text(self.query),
                text(self.server.as_bytes()),
                Value::bigint(self.duration_ms),
                Value::varchar(self.response_type.to_string()),
                error,
                text(self.client_address.as_bytes()),
            ],
        )
        .to_varchar_bytes()
    }
}
