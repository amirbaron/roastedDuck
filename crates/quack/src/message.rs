//! The messages of the protocol, byte-compatible with DuckDB's (`quack_message.cpp`).
//!
//! A message is a header object and a body object in DuckDB's binary serialization. The two
//! that carry the rows of a stream have a blob of chunks behind them ([`crate::payload`]).
//! A client sends a [`Request`] and a server answers with a [`Response`]; each side reads
//! only the other's kind.

use roastedduck_common::{ByteString, Error, ErrorKind, OrderedMap, Result};
use roastedduck_serde::binary::{BinaryDeserializer, BinarySerializer};
use roastedduck_serde::{Deserializer, OptionalIdx, SerializationOptions, Serializer, StorageCompatibility};
use roastedduck_types::{DataChunk, LogicalType};

use crate::payload::{ChunkPayload, read_chunk, read_chunks};

/// The version of the protocol both sides must speak (`QUACK_VERSION`).
pub const QUACK_VERSION: u64 = 3;

/// The longest lease of a connection both sides accept, in seconds.
pub const MAX_HEARTBEAT_TIMEOUT_SECONDS: u64 = i64::MAX as u64 / 1000;

/// The version of DuckDB each side reports in the handshake.
const DUCKDB_VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

macro_rules! message_types {
    ($($(#[$doc:meta])* $name:ident = $number:literal, $text:literal;)*) => {
        /// The kind of a message (`MessageType`).
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum MessageType {
            $($(#[$doc])* $name,)*
            /// A number this version of the protocol does not know.
            Unknown(u8),
        }

        impl MessageType {
            const fn from_number(number: u8) -> Self {
                match number {
                    $($number => Self::$name,)*
                    _ => Self::Unknown(number),
                }
            }

            const fn number(self) -> u8 {
                match self {
                    $(Self::$name => $number,)*
                    Self::Unknown(number) => number,
                }
            }
        }

        impl std::fmt::Display for MessageType {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                match self {
                    $(Self::$name => f.write_str($text),)*
                    Self::Unknown(number) => write!(f, "UNKNOWN({number})"),
                }
            }
        }
    };
}

message_types! {
    Invalid = 0, "INVALID";
    ConnectionRequest = 1, "CONNECTION_REQUEST";
    ConnectionResponse = 2, "CONNECTION_RESPONSE";
    PrepareRequest = 3, "PREPARE_REQUEST";
    PrepareResponse = 4, "PREPARE_RESPONSE";
    FetchRequest = 7, "FETCH_REQUEST";
    FetchResponse = 8, "FETCH_RESPONSE";
    SendDataRequest = 9, "SEND_DATA_REQUEST";
    SuccessResponse = 10, "SUCCESS_RESPONSE";
    DisconnectMessage = 11, "DISCONNECT_MESSAGE";
    CancelRequest = 12, "CANCEL_REQUEST";
    SendDataResponse = 14, "SEND_DATA_RESPONSE";
    Acknowledgement = 15, "ACKNOWLEDGEMENT";
    HeartbeatRequest = 16, "HEARTBEAT_REQUEST";
    ErrorResponse = 100, "ERROR_RESPONSE";
}

impl MessageType {
    /// The type of the answer to a request that succeeds.
    #[must_use]
    pub const fn response(self) -> Self {
        match self {
            Self::ConnectionRequest => Self::ConnectionResponse,
            Self::PrepareRequest => Self::PrepareResponse,
            Self::FetchRequest => Self::FetchResponse,
            Self::SendDataRequest => Self::SendDataResponse,
            _ => Self::SuccessResponse,
        }
    }
}

/// What comes in front of every message (`MessageHeader`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub message_type: MessageType,
    /// The connection the message is about; empty in responses other than that to a
    /// connection request.
    pub connection_id: String,
    /// The number of the client's query, which puts the logs of both sides together.
    pub client_query_id: Option<u64>,
}

impl Header {
    fn write(&self, serializer: &mut dyn Serializer) -> Result<()> {
        serializer.write_property(1, "type", &self.message_type.number())?;
        serializer.write_property_with_default(2, "connection_id", &self.connection_id)?;
        serializer.write_property(3, "client_query_id", &OptionalIdx(self.client_query_id))
    }

    /// Reads the header a message starts with, leaving `deserializer` at its body.
    pub fn read(deserializer: &mut BinaryDeserializer<'_>) -> Result<Self> {
        object(deserializer, |d| {
            Ok(Self {
                message_type: MessageType::from_number(d.read_property(1, "type")?),
                connection_id: d.read_property_with_default(2, "connection_id")?,
                client_query_id: d.read_property::<OptionalIdx>(3, "client_query_id")?.0,
            })
        })
    }
}

/// Reads the properties of a top-level object.
fn object<T>(
    deserializer: &mut BinaryDeserializer<'_>,
    read: impl FnOnce(&mut dyn Deserializer) -> Result<T>,
) -> Result<T> {
    deserializer.begin()?;
    let value = read(deserializer)?;
    deserializer.end()?;
    Ok(value)
}

/// How messages and chunks are written: as a database of DuckDB 2.0 stores them.
pub(crate) fn serialization_options() -> Result<SerializationOptions> {
    Ok(SerializationOptions {
        compatibility: StorageCompatibility::from_version_name("v2.0.0")?,
        ..SerializationOptions::default()
    })
}

/// Writes a header and a body.
fn encode(header: &Header, body: impl FnOnce(&mut dyn Serializer) -> Result<()>) -> Result<Vec<u8>> {
    let mut serializer = BinarySerializer::new(serialization_options()?);
    serializer.begin();
    header.write(&mut serializer)?;
    serializer.end();
    serializer.begin();
    body(&mut serializer)?;
    serializer.end();
    Ok(serializer.into_bytes())
}

fn write_index(s: &mut dyn Serializer, field_id: u16, tag: &'static str, index: Option<u64>) -> Result<()> {
    s.write_optional(field_id, tag, index.is_none(), &OptionalIdx(index))
}

fn read_index(d: &mut dyn Deserializer, field_id: u16, tag: &'static str) -> Result<Option<u64>> {
    Ok(d.read_optional::<OptionalIdx>(field_id, tag)?
        .and_then(|index| index.0))
}

/// Opens a connection (`ConnectionRequestMessage`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionRequest {
    pub auth_string: String,
    pub client_id: String,
    pub client_duckdb_version: String,
    pub client_platform: String,
    pub min_supported_quack_version: u64,
    pub max_supported_quack_version: u64,
    pub heartbeat_timeout_seconds: u64,
}

impl ConnectionRequest {
    /// A request of this process, which runs on `platform`.
    pub fn new(
        auth_string: String,
        client_id: String,
        platform: String,
        heartbeat_timeout_seconds: u64,
    ) -> Self {
        Self {
            auth_string,
            client_id,
            client_duckdb_version: DUCKDB_VERSION.to_owned(),
            client_platform: platform,
            min_supported_quack_version: QUACK_VERSION,
            max_supported_quack_version: QUACK_VERSION,
            heartbeat_timeout_seconds,
        }
    }

    fn write(&self, s: &mut dyn Serializer) -> Result<()> {
        s.write_property_with_default(1, "auth_string", &self.auth_string)?;
        s.write_property_with_default(2, "client_duckdb_version", &self.client_duckdb_version)?;
        s.write_property_with_default(3, "client_platform", &self.client_platform)?;
        s.write_property_with_default(
            4,
            "min_supported_quack_version",
            &self.min_supported_quack_version,
        )?;
        s.write_property_with_default(
            5,
            "max_supported_quack_version",
            &self.max_supported_quack_version,
        )?;
        s.write_property_with_default(6, "client_id", &self.client_id)?;
        s.write_property_with_default(7, "heartbeat_timeout_seconds", &self.heartbeat_timeout_seconds)
    }

    fn read(d: &mut dyn Deserializer) -> Result<Self> {
        Ok(Self {
            auth_string: d.read_property_with_default(1, "auth_string")?,
            client_duckdb_version: d.read_property_with_default(2, "client_duckdb_version")?,
            client_platform: d.read_property_with_default(3, "client_platform")?,
            min_supported_quack_version: d.read_property_with_default(4, "min_supported_quack_version")?,
            max_supported_quack_version: d.read_property_with_default(5, "max_supported_quack_version")?,
            client_id: d.read_property_with_default(6, "client_id")?,
            heartbeat_timeout_seconds: d.read_property_with_default(7, "heartbeat_timeout_seconds")?,
        })
    }
}

/// Runs a query, whose rows then come in batches (`PrepareRequestMessage`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrepareRequest {
    pub sql: ByteString,
    /// Names the query in later messages. Queries of the client itself, which load the
    /// catalog, have the number zero.
    pub query_uuid: i128,
    /// The rows the response may carry; `None` leaves it to the server.
    pub inline_rows: Option<u64>,
}

/// Asks for one batch of a query (`FetchRequestMessage`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FetchRequest {
    pub query_uuid: i128,
    /// The batch wanted, from 1.
    pub batch_index: u64,
    /// The client has every batch up to this one.
    pub ack_index: u64,
}

/// One batch of the rows an INSERT reads from the client (`SendDataRequestMessage`).
#[derive(Clone, Debug)]
pub struct SendDataRequest<Chunks> {
    pub stream_id: String,
    pub chunks: Chunks,
    /// Set in the last message: how many batches there were.
    pub total_batches: Option<u64>,
    /// The number of this batch, from 1; the last message has none.
    pub batch_index: Option<u64>,
}

/// The messages of a client.
#[derive(Debug)]
pub enum Request {
    Connect(ConnectionRequest),
    Prepare(PrepareRequest),
    Fetch(FetchRequest),
    SendData(SendDataRequest<Vec<DataChunk>>),
    Disconnect,
    /// Stops a query, whichever runs if the number is zero.
    Cancel {
        query_uuid: i128,
    },
    /// The client has the whole result and will not ask for it again.
    Acknowledge {
        query_uuid: i128,
    },
    Heartbeat,
}

impl Request {
    pub const fn message_type(&self) -> MessageType {
        match self {
            Self::Connect(_) => MessageType::ConnectionRequest,
            Self::Prepare(_) => MessageType::PrepareRequest,
            Self::Fetch(_) => MessageType::FetchRequest,
            Self::SendData(_) => MessageType::SendDataRequest,
            Self::Disconnect => MessageType::DisconnectMessage,
            Self::Cancel { .. } => MessageType::CancelRequest,
            Self::Acknowledge { .. } => MessageType::Acknowledgement,
            Self::Heartbeat => MessageType::HeartbeatRequest,
        }
    }

    /// The bytes of the message. Batches of rows are not written here but by
    /// [`encode_send_data`], which has their chunks as bytes already.
    pub fn encode(&self, connection_id: &str, client_query_id: Option<u64>) -> Result<Vec<u8>> {
        let header = Header {
            message_type: self.message_type(),
            connection_id: connection_id.to_owned(),
            client_query_id,
        };
        encode(&header, |s| match self {
            Self::Connect(request) => request.write(s),
            Self::Prepare(request) => {
                s.write_property_with_default(1, "sql_query", &request.sql)?;
                s.write_property(2, "query_uuid", &request.query_uuid)?;
                write_index(s, 3, "inline_rows", request.inline_rows)
            }
            Self::Fetch(request) => {
                s.write_property(1, "query_uuid", &request.query_uuid)?;
                s.write_property_with_default(2, "batch_index", &request.batch_index)?;
                s.write_property_with_default(3, "ack_index", &request.ack_index)
            }
            Self::SendData(request) if request.chunks.is_empty() => write_send_data(s, request, 0),
            Self::SendData(_) => Err(Error::internal("Quack: a batch of rows is encoded as a payload")),
            Self::Cancel { query_uuid } => s.write_property(1, "query_uuid", query_uuid),
            Self::Acknowledge { query_uuid } => {
                s.write_property_with_explicit_default(1, "query_uuid", query_uuid, &0)
            }
            Self::Disconnect | Self::Heartbeat => Ok(()),
        })
    }

    /// Whether a server answers messages of this kind (`ServerSupportsMessage`).
    pub const fn is_request(message_type: MessageType) -> bool {
        matches!(
            message_type,
            MessageType::ConnectionRequest
                | MessageType::PrepareRequest
                | MessageType::FetchRequest
                | MessageType::SendDataRequest
                | MessageType::DisconnectMessage
                | MessageType::CancelRequest
                | MessageType::Acknowledgement
                | MessageType::HeartbeatRequest
        )
    }

    /// Reads the body, and the rows, of the message whose header is `header`.
    pub fn read(deserializer: &mut BinaryDeserializer<'_>, header: &Header) -> Result<Self> {
        let mut chunk_count = 0;
        let mut request = object(deserializer, |d| {
            Ok(match header.message_type {
                MessageType::ConnectionRequest => Self::Connect(ConnectionRequest::read(d)?),
                MessageType::PrepareRequest => Self::Prepare(PrepareRequest {
                    sql: d.read_property_with_default(1, "sql_query")?,
                    query_uuid: d.read_property(2, "query_uuid")?,
                    inline_rows: read_index(d, 3, "inline_rows")?,
                }),
                MessageType::FetchRequest => Self::Fetch(FetchRequest {
                    query_uuid: d.read_property(1, "query_uuid")?,
                    batch_index: d.read_property_with_default(2, "batch_index")?,
                    ack_index: d.read_property_with_default(3, "ack_index")?,
                }),
                MessageType::SendDataRequest => {
                    let stream_id = d.read_property_with_default(1, "stream_id")?;
                    chunk_count = d.read_property_with_default(2, "chunk_count")?;
                    Self::SendData(SendDataRequest {
                        stream_id,
                        chunks: Vec::new(),
                        total_batches: read_index(d, 3, "total_batches")?,
                        batch_index: read_index(d, 4, "batch_index")?,
                    })
                }
                MessageType::DisconnectMessage => Self::Disconnect,
                MessageType::CancelRequest => Self::Cancel {
                    query_uuid: d.read_property(1, "query_uuid")?,
                },
                MessageType::Acknowledgement => Self::Acknowledge {
                    query_uuid: d.read_property_with_explicit_default(1, "query_uuid", 0)?,
                },
                MessageType::HeartbeatRequest => Self::Heartbeat,
                other => return Err(unsupported(other)),
            })
        })?;
        if let Self::SendData(request) = &mut request {
            request.chunks = read_chunks(deserializer, chunk_count)?;
        }
        Ok(request)
    }
}

fn unsupported(message_type: MessageType) -> Error {
    Error::invalid_input(format!(
        "Unsupported type for message deserialization: {message_type}"
    ))
}

fn write_send_data<Chunks>(
    s: &mut dyn Serializer,
    request: &SendDataRequest<Chunks>,
    chunk_count: u64,
) -> Result<()> {
    s.write_property_with_default(1, "stream_id", &request.stream_id)?;
    s.write_property_with_default(2, "chunk_count", &chunk_count)?;
    write_index(s, 3, "total_batches", request.total_batches)?;
    write_index(s, 4, "batch_index", request.batch_index)
}

/// Turns the payload of `request` into the message that sends it.
pub fn encode_send_data(
    request: SendDataRequest<ChunkPayload>,
    connection_id: &str,
    client_query_id: Option<u64>,
) -> Result<MessageBytes> {
    let header = Header {
        message_type: MessageType::SendDataRequest,
        connection_id: connection_id.to_owned(),
        client_query_id,
    };
    let front = encode(&header, |s| {
        write_send_data(s, &request, request.chunks.chunk_count())
    })?;
    Ok(request.chunks.with_header(&front))
}

/// The bytes of a message, behind unused room for a longer header.
#[derive(Debug)]
pub struct MessageBytes {
    pub(crate) buffer: Vec<u8>,
    pub(crate) start: usize,
}

impl MessageBytes {
    pub fn as_slice(&self) -> &[u8] {
        &self.buffer[self.start..]
    }
}

impl From<Vec<u8>> for MessageBytes {
    fn from(buffer: Vec<u8>) -> Self {
        Self { buffer, start: 0 }
    }
}

/// The answer to a connection request (`ConnectionResponseMessage`); the header has the id
/// of the connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionResponse {
    pub server_duckdb_version: String,
    pub server_platform: String,
    pub quack_version: u64,
    pub heartbeat_timeout_seconds: u64,
}

impl ConnectionResponse {
    /// The answer of this process, which runs on `platform`.
    pub fn new(platform: String, heartbeat_timeout_seconds: u64) -> Self {
        Self {
            server_duckdb_version: DUCKDB_VERSION.to_owned(),
            server_platform: platform,
            quack_version: QUACK_VERSION,
            heartbeat_timeout_seconds,
        }
    }
}

/// The columns of a query's result, and its first rows (`PrepareResponseMessage`).
#[derive(Clone, Debug, PartialEq)]
pub struct PrepareResponse<Rows> {
    pub types: Vec<LogicalType>,
    pub names: Vec<ByteString>,
    /// Whether there may be more rows than these.
    pub needs_more_fetch: bool,
    pub rows: Rows,
    pub query_uuid: i128,
}

/// One batch of a result, or its end (`FetchResponseMessage`).
#[derive(Clone, Debug, PartialEq)]
pub struct FetchResponse<Rows> {
    /// The batch; none at the end of the result.
    pub rows: Rows,
    /// At the end of the result: how many batches there were.
    pub total_batches: Option<u64>,
    pub batch_index: Option<u64>,
}

/// The messages of a server, as a client reads them.
#[derive(Debug)]
pub enum Response {
    Connected(ConnectionResponse),
    Prepared(PrepareResponse<Vec<DataChunk>>),
    Fetched(FetchResponse<Vec<DataChunk>>),
    /// The server took a batch of rows. The number of batches it takes next is reserved for
    /// later versions of the protocol.
    DataAccepted {
        accept_budget: Option<u64>,
    },
    Success,
    Error(ErrorResponse),
}

impl Response {
    pub const fn message_type(&self) -> MessageType {
        match self {
            Self::Connected(_) => MessageType::ConnectionResponse,
            Self::Prepared(_) => MessageType::PrepareResponse,
            Self::Fetched(_) => MessageType::FetchResponse,
            Self::DataAccepted { .. } => MessageType::SendDataResponse,
            Self::Success => MessageType::SuccessResponse,
            Self::Error(_) => MessageType::ErrorResponse,
        }
    }

    /// Reads a whole message.
    pub fn decode(bytes: &[u8]) -> Result<(Header, Self)> {
        let mut deserializer = BinaryDeserializer::from_peer(bytes);
        let header = Header::read(&mut deserializer)?;
        let mut chunk_count = 0;
        let mut response = object(&mut deserializer, |d| {
            Ok(match header.message_type {
                MessageType::ConnectionResponse => Self::Connected(ConnectionResponse {
                    server_duckdb_version: d.read_property_with_default(1, "server_duckdb_version")?,
                    server_platform: d.read_property_with_default(2, "server_platform")?,
                    quack_version: d.read_property_with_default(3, "quack_version")?,
                    heartbeat_timeout_seconds: d
                        .read_property_with_default(4, "heartbeat_timeout_seconds")?,
                }),
                MessageType::PrepareResponse => Self::Prepared(read_prepare_response(d)?),
                MessageType::FetchResponse => {
                    chunk_count = d.read_property_with_default(1, "chunk_count")?;
                    Self::Fetched(FetchResponse {
                        rows: Vec::new(),
                        total_batches: read_index(d, 2, "total_batches")?,
                        batch_index: read_index(d, 3, "batch_index")?,
                    })
                }
                MessageType::SendDataResponse => Self::DataAccepted {
                    accept_budget: d.read_property::<OptionalIdx>(1, "accept_budget")?.0,
                },
                MessageType::SuccessResponse => Self::Success,
                MessageType::ErrorResponse => Self::Error(ErrorResponse::read(d)?),
                other => return Err(unsupported(other)),
            })
        })?;
        if let Self::Fetched(response) = &mut response {
            response.rows = read_chunks(&mut deserializer, chunk_count)?;
        }
        Ok((header, response))
    }
}

fn read_prepare_response(d: &mut dyn Deserializer) -> Result<PrepareResponse<Vec<DataChunk>>> {
    let types = d
        .read_optional::<Vec<LogicalType>>(1, "result_types")?
        .unwrap_or_default();
    let names = d.read_optional(2, "result_names")?.unwrap_or_default();
    let needs_more_fetch = d.read_property_with_default(3, "needs_more_fetch")?;
    let mut rows = Vec::new();
    if d.on_optional_property_begin(4, "results")? {
        d.read_list(|d, _| {
            if !d.on_nullable_begin()? {
                return Err(Error::serialization(
                    "Failed to deserialize: a result chunk is NULL",
                ));
            }
            d.on_object_begin()?;
            rows.push(d.read_object_property(300, "chunk", |d| read_chunk(d))?);
            d.on_object_end()?;
            d.on_nullable_end()
        })?;
        d.on_optional_property_end(true)?;
    } else {
        d.on_optional_property_end(false)?;
    }
    Ok(PrepareResponse {
        types,
        names,
        needs_more_fetch,
        rows,
        query_uuid: d.read_property(5, "query_uuid")?,
    })
}

const fn response_header(message_type: MessageType, connection_id: String) -> Header {
    Header {
        message_type,
        connection_id,
        client_query_id: None,
    }
}

impl ConnectionResponse {
    /// The message that gives a client its connection.
    pub fn encode(&self, connection_id: String) -> Result<Vec<u8>> {
        let header = response_header(MessageType::ConnectionResponse, connection_id);
        encode(&header, |s| {
            s.write_property_with_default(1, "server_duckdb_version", &self.server_duckdb_version)?;
            s.write_property_with_default(2, "server_platform", &self.server_platform)?;
            s.write_property_with_default(3, "quack_version", &self.quack_version)?;
            s.write_property_with_default(4, "heartbeat_timeout_seconds", &self.heartbeat_timeout_seconds)
        })
    }
}

impl PrepareResponse<&[ChunkPayload]> {
    /// The message, with the chunks of the payloads as they are.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut s = BinarySerializer::new(serialization_options()?);
        s.begin();
        response_header(MessageType::PrepareResponse, String::new()).write(&mut s)?;
        s.end();
        s.begin();
        self.write_columns(&mut s)?;
        let count: u64 = self.rows.iter().map(ChunkPayload::chunk_count).sum();
        if count > 0 {
            s.on_property_begin(4, "results");
            s.on_list_begin(count as usize);
            for chunk in self.rows.iter().flat_map(ChunkPayload::chunks) {
                s.on_nullable_begin(true);
                s.on_object_begin();
                s.on_property_begin(300, "chunk");
                s.append_object(chunk);
                s.on_object_end();
            }
        }
        (&mut s as &mut dyn Serializer).write_property(5, "query_uuid", &self.query_uuid)?;
        s.end();
        Ok(s.into_bytes())
    }

    fn write_columns(&self, s: &mut dyn Serializer) -> Result<()> {
        s.write_optional(1, "result_types", self.types.is_empty(), &self.types)?;
        s.write_optional(2, "result_names", self.names.is_empty(), &self.names)?;
        s.write_property_with_default(3, "needs_more_fetch", &self.needs_more_fetch)
    }
}

fn write_fetch_response(
    s: &mut dyn Serializer,
    chunk_count: u64,
    total_batches: Option<u64>,
    batch_index: Option<u64>,
) -> Result<()> {
    s.write_property_with_default(1, "chunk_count", &chunk_count)?;
    write_index(s, 2, "total_batches", total_batches)?;
    write_index(s, 3, "batch_index", batch_index)
}

impl FetchResponse<ChunkPayload> {
    /// The message that carries a batch.
    pub fn encode(self) -> Result<MessageBytes> {
        let header = response_header(MessageType::FetchResponse, String::new());
        let front = encode(&header, |s| {
            write_fetch_response(s, self.rows.chunk_count(), self.total_batches, self.batch_index)
        })?;
        Ok(self.rows.with_header(&front))
    }
}

/// The message that ends a result of `total_batches` batches.
pub fn encode_end_of_result(total_batches: Option<u64>) -> Result<Vec<u8>> {
    let header = response_header(MessageType::FetchResponse, String::new());
    encode(&header, |s| write_fetch_response(s, 0, total_batches, None))
}

/// The answer to a batch of rows.
pub fn encode_data_accepted() -> Result<Vec<u8>> {
    let header = response_header(MessageType::SendDataResponse, String::new());
    encode(&header, |s| {
        s.write_property(1, "accept_budget", &OptionalIdx(None))
    })
}

/// The answer to a message that has no other.
pub fn encode_success() -> Result<Vec<u8>> {
    encode(
        &response_header(MessageType::SuccessResponse, String::new()),
        |_| Ok(()),
    )
}

/// An error of the server (`ErrorResponse`). Its category and extra info travel with it, so a
/// catalog error stays one at the client.
#[derive(Clone, Debug)]
pub struct ErrorResponse {
    pub error: Error,
    /// The database of the server is unusable, and the connection with it.
    pub must_invalidate: bool,
}

/// The key under which the client keeps the category of an error it had to change. It is in
/// the extra info, so that it survives a server that is itself a client of another.
pub const ORIGINAL_EXCEPTION_TYPE: &str = "original_exception_type";

/// Whether an entry of the extra info means something in another process. The position is one
/// in the server's SQL, the stack trace would show the layout of its binary, and the other two
/// are the category and the message, which have fields of their own.
fn is_transferable(key: &str) -> bool {
    !matches!(
        key,
        "exception_type" | "exception_message" | "position" | "stack_trace" | "stack_trace_pointers"
    )
}

impl ErrorResponse {
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut extra_info: OrderedMap<ByteString, ByteString> = OrderedMap::new();
        for (key, value) in self.error.extra_info() {
            if is_transferable(key) {
                extra_info.insert(ByteString::from(key), ByteString::from(value));
            }
        }
        encode(&response_header(MessageType::ErrorResponse, String::new()), |s| {
            s.write_property_with_default(1, "message", &ByteString::from(self.error.raw_message_bytes()))?;
            s.write_property_with_default(2, "exception_type", &self.error.kind().display_name().to_owned())?;
            s.write_optional(3, "extra_info", extra_info.is_empty(), &extra_info)?;
            s.write_property_with_default(4, "must_invalidate", &self.must_invalidate)
        })
    }

    /// Reads the error, as one that is safe to raise here (`ErrorResponse::FromWire`).
    fn read(d: &mut dyn Deserializer) -> Result<Self> {
        let message: ByteString = d.read_property_with_default(1, "message")?;
        let category: ByteString = d.read_property_with_default(2, "exception_type")?;
        let extra_info: OrderedMap<String, ByteString> =
            d.read_optional(3, "extra_info")?.unwrap_or_default();
        let must_invalidate = d.read_property_with_default(4, "must_invalidate")?;
        // The server may be of a version with other categories.
        let kind = std::str::from_utf8(category.as_ref())
            .ok()
            .and_then(ErrorKind::from_display_name)
            .filter(|kind| *kind != ErrorKind::Invalid)
            .unwrap_or(ErrorKind::InvalidInput);
        // These two invalidate the database they are raised in. The verdict is about the
        // server's, and must not reach this one.
        let severe = matches!(kind, ErrorKind::Internal | ErrorKind::Fatal);
        let mut error = if severe {
            let mut text = format!("{} Error on the Quack server: ", kind.display_name()).into_bytes();
            text.extend_from_slice(message.as_ref());
            Error::new_bytes(ErrorKind::InvalidInput, text)
        } else {
            Error::new_bytes(kind, message.into_bytes())
        };
        for (key, value) in extra_info.iter() {
            if is_transferable(key) {
                error = error.with_extra_info(key.clone(), value.clone());
            }
        }
        if severe {
            error = error.with_extra_info(ORIGINAL_EXCEPTION_TYPE, kind.display_name());
        }
        Ok(Self {
            error,
            must_invalidate,
        })
    }
}

#[cfg(test)]
mod tests {
    use roastedduck_types::Vector;

    use super::*;
    use crate::payload::PayloadWriter;

    fn chunk(rows: i32) -> DataChunk {
        let mut column = Vector::flat(LogicalType::INTEGER, rows as usize);
        for (row, value) in column.values_mut::<i32>().iter_mut().enumerate() {
            *value = row as i32;
        }
        DataChunk::new(vec![column], rows as usize)
    }

    fn payload(chunks: &[DataChunk]) -> ChunkPayload {
        let mut writer = PayloadWriter::new(0).unwrap();
        for chunk in chunks {
            writer.append(chunk).unwrap();
        }
        writer.finish()
    }

    fn read_request(bytes: &[u8]) -> Result<(Header, Request)> {
        let mut deserializer = BinaryDeserializer::from_peer(bytes);
        let header = Header::read(&mut deserializer)?;
        let request = Request::read(&mut deserializer, &header)?;
        Ok((header, request))
    }

    fn assert_rows(chunks: &[DataChunk], expected: &[usize]) {
        let rows: Vec<usize> = chunks.iter().map(DataChunk::len).collect();
        assert_eq!(rows, expected);
        for chunk in chunks {
            for row in 0..chunk.len() {
                let value = chunk.columns()[0].get_value(row);
                assert_eq!(value, roastedduck_types::Value::integer(row as i32));
            }
        }
    }

    #[test]
    fn requests_come_back_as_they_were_sent() {
        let requests = [
            Request::Connect(ConnectionRequest::new(
                "secret".into(),
                "me".into(),
                "osx_arm64".into(),
                60,
            )),
            Request::Prepare(PrepareRequest {
                sql: "SELECT 1".into(),
                query_uuid: -5,
                inline_rows: Some(0),
            }),
            Request::Fetch(FetchRequest {
                query_uuid: 1 << 100,
                batch_index: 3,
                ack_index: 0,
            }),
            Request::Disconnect,
            Request::Cancel { query_uuid: 0 },
            Request::Acknowledge { query_uuid: 0 },
            Request::Heartbeat,
        ];
        for request in requests {
            let bytes = request.encode("id", Some(7)).unwrap();
            let (header, decoded) = read_request(&bytes).unwrap();
            assert_eq!(
                (header.connection_id.as_str(), header.client_query_id),
                ("id", Some(7))
            );
            assert_eq!(format!("{decoded:?}"), format!("{request:?}"));
        }
    }

    #[test]
    fn rows_travel_in_both_directions() {
        let chunks = [chunk(3), chunk(2048)];
        let request = SendDataRequest {
            stream_id: "stream".to_owned(),
            chunks: payload(&chunks),
            total_batches: None,
            batch_index: Some(4),
        };
        let bytes = encode_send_data(request, "id", None).unwrap();
        let (_, Request::SendData(request)) = read_request(bytes.as_slice()).unwrap() else {
            panic!("not a batch of rows");
        };
        assert_eq!((request.batch_index, request.total_batches), (Some(4), None));
        assert_rows(&request.chunks, &[3, 2048]);

        let response = FetchResponse {
            rows: payload(&chunks),
            total_batches: None,
            batch_index: Some(1),
        };
        let bytes = response.encode().unwrap();
        let (_, Response::Fetched(response)) = Response::decode(bytes.as_slice()).unwrap() else {
            panic!("not a batch of rows");
        };
        assert_rows(&response.rows, &[3, 2048]);

        let payloads = [payload(&chunks), payload(&[chunk(1)])];
        let response = PrepareResponse {
            types: vec![LogicalType::INTEGER],
            names: vec!["i".into()],
            needs_more_fetch: true,
            rows: payloads.as_slice(),
            query_uuid: 9,
        };
        let (_, Response::Prepared(response)) = Response::decode(&response.encode().unwrap()).unwrap() else {
            panic!("not a prepared query");
        };
        assert_eq!(response.names, vec![ByteString::from("i")]);
        assert_rows(&response.rows, &[3, 2048, 1]);
    }

    #[test]
    fn a_long_header_moves_the_rows() {
        let request = SendDataRequest {
            stream_id: "s".repeat(1000),
            chunks: payload(&[chunk(5)]),
            total_batches: None,
            batch_index: Some(1),
        };
        let bytes = encode_send_data(request, "id", None).unwrap();
        let (_, Request::SendData(request)) = read_request(bytes.as_slice()).unwrap() else {
            panic!("not a batch of rows");
        };
        assert_rows(&request.chunks, &[5]);
    }

    fn sent_error(error: Error) -> Error {
        let bytes = ErrorResponse {
            error,
            must_invalidate: false,
        }
        .encode()
        .unwrap();
        match Response::decode(&bytes).unwrap() {
            (_, Response::Error(response)) => response.error,
            other => panic!("not an error: {other:?}"),
        }
    }

    #[test]
    fn errors_keep_their_category_but_do_not_spread_harm() {
        let error = Error::catalog("no table t")
            .with_extra_info("name", "t")
            .with_extra_info("position", "12");
        let received = sent_error(error);
        assert_eq!(received.to_string(), "Catalog Error: no table t");
        assert_eq!(received.extra_info(), vec![("name", b"t".as_slice())]);

        let received = sent_error(Error::new(ErrorKind::Fatal, "broken"));
        assert_eq!(
            received.to_string(),
            "Invalid Input Error: FATAL Error on the Quack server: broken"
        );
        assert_eq!(
            received.extra_info(),
            vec![(ORIGINAL_EXCEPTION_TYPE, b"FATAL".as_slice())]
        );
    }

    #[test]
    fn broken_messages_are_errors() {
        let request = SendDataRequest {
            stream_id: "stream".to_owned(),
            chunks: payload(&[chunk(3)]),
            total_batches: None,
            batch_index: Some(4),
        };
        let bytes = encode_send_data(request, "id", None).unwrap();
        let bytes = bytes.as_slice();
        for end in 0..bytes.len() {
            assert!(
                read_request(&bytes[..end]).is_err(),
                "{end} bytes of {}",
                bytes.len()
            );
        }
        for position in 0..bytes.len() {
            for bit in 0..8 {
                let mut damaged = bytes.to_vec();
                damaged[position] ^= 1 << bit;
                // Any answer will do, but not a panic.
                let _ = read_request(&damaged);
            }
        }
        // A server's message is not a request.
        assert!(read_request(&encode_success().unwrap()).is_err());
    }
}
