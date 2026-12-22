//! Answers the messages of the clients of one server (`QuackServer`).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use roastedduck_common::{Error, Result};
use roastedduck_quack::http::server::{Reply, Service};
use roastedduck_quack::message::{
    self, ConnectionRequest, ConnectionResponse, ErrorResponse, Header, MAX_HEARTBEAT_TIMEOUT_SECONDS,
    MessageType, PrepareRequest, PrepareResponse, QUACK_VERSION, Request, SendDataRequest,
};
use roastedduck_quack::random;
use roastedduck_serde::binary::BinaryDeserializer;
use roastedduck_types::DataChunk;

use super::callbacks::Callbacks;
use super::log::{self, Record};
use super::result_stream::Served;
use super::session::{Session, Snapshot};
use super::settings;
use crate::Database;
use crate::database::DatabaseInstance;

/// How often the leases and the kept results are looked at when no message comes.
const SWEEP_INTERVAL: Duration = Duration::from_secs(1);
/// How often at most when many do.
const MIN_SWEEP_INTERVAL: Duration = Duration::from_millis(50);

/// The clients of a server, and what it needs to answer them.
#[derive(Debug)]
pub(super) struct Server {
    instance: Weak<DatabaseInstance>,
    token: String,
    /// Makes the hash of a client's id one that only this server can compute.
    hash_key: String,
    callbacks: Callbacks,
    sessions: Mutex<Sessions>,
    /// Told when the server closes.
    closing: Condvar,
}

#[derive(Debug, Default)]
struct Sessions {
    open: HashMap<String, Arc<Session>>,
    /// Set when the server closes: there are no new sessions.
    is_closed: bool,
    /// When, and with which time to live, the kept results were looked through.
    last_sweep: Option<(Instant, u64)>,
}

fn unknown_session() -> Error {
    Error::invalid_input("Invalid connection id")
}

impl Server {
    pub(super) fn new(instance: Weak<DatabaseInstance>, token: String) -> Result<Self> {
        Ok(Self {
            callbacks: Callbacks::new(Weak::clone(&instance)),
            instance,
            token,
            hash_key: random::random_token()?,
            sessions: Mutex::default(),
            closing: Condvar::new(),
        })
    }

    fn sessions(&self) -> MutexGuard<'_, Sessions> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn all_sessions(&self) -> Vec<Arc<Session>> {
        self.sessions().open.values().cloned().collect()
    }

    pub(super) fn session_count(&self) -> usize {
        self.sessions().open.len()
    }

    pub(super) fn snapshots(&self) -> Vec<Snapshot> {
        self.all_sessions()
            .iter()
            .map(|session| session.snapshot())
            .collect()
    }

    /// Ends every session and starts no more.
    pub(super) fn close(&self) {
        let sessions = {
            let mut sessions = self.sessions();
            sessions.is_closed = true;
            std::mem::take(&mut sessions.open)
        };
        self.closing.notify_all();
        self.callbacks.close();
        for session in sessions.into_values() {
            session.close("connection closed during fetch");
        }
    }

    /// Gives up clients that are gone and results nobody asks for, until the server closes.
    ///
    /// DuckDB looks at them only when a message comes, so that the query of the last client
    /// that vanished runs on and keeps its locks and its memory.
    pub(super) fn sweep_until_closed(&self) {
        loop {
            {
                let sessions = self.sessions();
                let is_open = |sessions: &mut Sessions| !sessions.is_closed;
                let (sessions, _) = self
                    .closing
                    .wait_timeout_while(sessions, SWEEP_INTERVAL, is_open)
                    .unwrap_or_else(PoisonError::into_inner);
                if sessions.is_closed {
                    return;
                }
            }
            let Some(instance) = self.instance.upgrade() else {
                return;
            };
            self.sweep_results(&instance);
            for session in self.all_sessions() {
                if session.has_expired() {
                    self.expire(&session);
                }
            }
        }
    }

    /// Drops the kept results that are older than `quack_result_ttl` (`SweepExpiredCaches`).
    fn sweep_results(&self, instance: &DatabaseInstance) {
        let Some(time_to_live) = settings::RESULT_TTL.limit_for_database(instance) else {
            return;
        };
        let due = {
            let mut sessions = self.sessions();
            let now = Instant::now();
            let is_due = sessions.last_sweep.is_none_or(|(last, last_time_to_live)| {
                now.duration_since(last) >= MIN_SWEEP_INTERVAL || last_time_to_live != time_to_live
            });
            if !is_due {
                return;
            }
            sessions.last_sweep = Some((now, time_to_live));
            sessions.open.values().cloned().collect::<Vec<_>>()
        };
        for session in due {
            session.expire_cache(Duration::from_secs(time_to_live));
        }
    }

    /// Takes a session off the list; `false` if it was not on it.
    fn remove(&self, session: &Arc<Session>) -> bool {
        self.sessions().open.remove(&session.id).is_some()
    }

    fn expire(&self, session: &Arc<Session>) {
        self.remove(session);
        session.close("connection heartbeat lease expired");
    }

    fn session(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions().open.get(id).cloned()
    }

    /// Answers a message (`DispatchMessage`). `record` takes what the log shows of it, as far
    /// as it could be read.
    fn dispatch(
        &self,
        instance: &Arc<DatabaseInstance>,
        bytes: &[u8],
        record: &mut Received,
    ) -> Result<Reply> {
        if let Some(original) = instance.validity.invalidated() {
            // Not even the token could be checked, and "Authentication failed" would mislead.
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "The server database has been invalidated and the server must be restarted before it can be used \
                 again. Original error: \"{original}\""
            )));
        }
        let mut deserializer = BinaryDeserializer::from_peer(bytes);
        let header = record.header.insert(Header::read(&mut deserializer)?);
        if !Request::is_request(header.message_type) {
            return Err(Error::invalid_input("Unsupported message type for server"));
        }
        // Before the rest is read: a peer without a session gets no work done.
        let session = if header.message_type == MessageType::ConnectionRequest {
            None
        } else {
            let session = self.session(&header.connection_id).ok_or_else(unknown_session)?;
            record.client_id_hash.clone_from(&session.client_id_hash);
            Some(session)
        };
        self.sweep_results(instance);
        let request = Request::read(&mut deserializer, header)?;
        if let Request::Prepare(request) = &request {
            record.query = request.sql.to_vec();
        }
        let Some(session) = session else {
            return match request {
                Request::Connect(request) => self.connect(instance, &request),
                _ => Err(unknown_session()),
            };
        };
        if !session.renew_lease() {
            self.expire(&session);
            return Err(Error::invalid_input("Connection heartbeat lease expired"));
        }
        match request {
            Request::Connect(_) => Err(unknown_session()),
            Request::Prepare(request) => self.prepare(instance, &session, &request),
            Request::Fetch(request) => {
                let served = session.fetch(
                    instance,
                    request.query_uuid,
                    request.batch_index,
                    request.ack_index,
                )?;
                Ok(match served {
                    Served::Batch(message) => Reply::Shared(message),
                    Served::End { total } => Reply::Owned(message::encode_end_of_result(total)?),
                })
            }
            Request::SendData(request) => receive(&session, request),
            Request::Cancel { query_uuid } => {
                session.cancel(query_uuid)?;
                success()
            }
            Request::Acknowledge { query_uuid } => {
                session.acknowledge(query_uuid)?;
                success()
            }
            Request::Heartbeat => success(),
            Request::Disconnect => {
                if !self.remove(&session) {
                    return Err(Error::invalid_input(
                        "Connection does not exist / already disconnected",
                    ));
                }
                session.close("connection closed during fetch");
                success()
            }
        }
    }

    fn connect(&self, instance: &Arc<DatabaseInstance>, request: &ConnectionRequest) -> Result<Reply> {
        let versions = request.min_supported_quack_version..=request.max_supported_quack_version;
        if !versions.contains(&QUACK_VERSION) {
            return Err(Error::invalid_input(format!(
                "Unsupported Quack version - server only supports version {QUACK_VERSION} of quack"
            )));
        }
        let heartbeat_timeout = request.heartbeat_timeout_seconds;
        if !(1..=MAX_HEARTBEAT_TIMEOUT_SECONDS).contains(&heartbeat_timeout) {
            return Err(Error::invalid_input(format!(
                "heartbeat_timeout out of range - must be between 1 and {MAX_HEARTBEAT_TIMEOUT_SECONDS} seconds"
            )));
        }
        let id = random::random_token()?;
        self.callbacks
            .authenticate(instance, &id, &request.auth_string, &self.token)?;
        let client_id_hash = if request.client_id.is_empty() {
            String::new()
        } else {
            random::client_hash(&self.hash_key, &request.client_id)?
        };
        let database = Database::from_instance(&self.instance)
            .ok_or_else(|| Error::invalid_input("Database was closed"))?;
        let session = Session::new(
            &database,
            id.clone(),
            client_id_hash,
            Duration::from_secs(heartbeat_timeout),
        )?;
        {
            let mut sessions = self.sessions();
            if sessions.is_closed {
                return Err(Error::invalid_input("Database was closed"));
            }
            sessions.open.insert(id.clone(), Arc::new(session));
        }
        let response = ConnectionResponse::new(crate::extensions::platform().to_owned(), heartbeat_timeout);
        Ok(Reply::Owned(response.encode(id)?))
    }

    fn prepare(
        &self,
        instance: &Arc<DatabaseInstance>,
        session: &Arc<Session>,
        request: &PrepareRequest,
    ) -> Result<Reply> {
        let sql = self.callbacks.authorize(instance, &session.id, &request.sql)?;
        let prepared = session.prepare(instance, request, sql)?;
        let response = PrepareResponse {
            types: prepared.columns.types.clone(),
            names: prepared.columns.names.clone(),
            needs_more_fetch: prepared.needs_more_fetch,
            rows: prepared.batches.as_slice(),
            query_uuid: request.query_uuid,
        };
        let bytes = response.encode()?;
        session.keep_inline(instance, prepared)?;
        Ok(Reply::Owned(bytes))
    }
}

fn success() -> Result<Reply> {
    message::encode_success().map(Reply::Owned)
}

/// Hands the client's rows to the statement that waits for them (`SEND_DATA`). Waits while the
/// statement has more of them than it can use, which slows down the client.
fn receive(session: &Session, request: SendDataRequest<Vec<DataChunk>>) -> Result<Reply> {
    let stream = session
        .client_streams
        .find(&request.stream_id)
        .ok_or_else(|| Error::invalid_input(format!("No active data stream '{}'", request.stream_id)))?;
    // The statement can fail before its scan gets to see that.
    if let Some(error) = session.statement_error() {
        return Err(error);
    }
    if !request.chunks.is_empty() {
        let index = request
            .batch_index
            .ok_or_else(|| Error::invalid_input("send_data_request is missing its batch index"))?;
        let mut bytes = 0;
        for chunk in &request.chunks {
            let types = chunk
                .columns()
                .iter()
                .map(roastedduck_types::Vector::logical_type);
            if !types.eq(&stream.types) {
                return Err(Error::invalid_input(format!(
                    "The rows sent for data stream '{}' do not have the types of its columns",
                    request.stream_id
                )));
            }
            bytes += chunk.allocation_size() as u64;
        }
        stream.buffer.push(index, request.chunks, bytes);
    }
    if request.total_batches.is_some() {
        stream.buffer.finish(request.total_batches);
    }
    match stream.buffer.error() {
        Some(error) => Err(error),
        None => message::encode_data_accepted().map(Reply::Owned),
    }
}

/// What the log shows of a message.
#[derive(Debug, Default)]
struct Received {
    header: Option<Header>,
    client_id_hash: String,
    query: Vec<u8>,
}

impl Received {
    /// Writes the row of a message to the log (`WriteRequestLog`). A row that cannot be written
    /// does not change the answer.
    fn log(&self, instance: &DatabaseInstance, client: IpAddr, started: Instant, outcome: &Result<Reply>) {
        let record = Record {
            message_type: self
                .header
                .as_ref()
                .map_or(MessageType::Invalid, |header| header.message_type),
            connection_id: self.header.as_ref().map_or("", |header| &header.connection_id),
            client_id_hash: &self.client_id_hash,
            client_query_id: self.header.as_ref().and_then(|header| header.client_query_id),
            query: &self.query,
            server: "",
            duration_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
            response_type: match outcome {
                Ok(_) => self
                    .header
                    .as_ref()
                    .map_or(MessageType::Invalid, |header| header.message_type.response()),
                Err(_) => MessageType::ErrorResponse,
            },
            error: outcome.as_ref().err(),
            client_address: &client.to_string(),
        };
        if let Ok(message) = record.message() {
            instance.log_manager.log_global(log::NAME, log::LEVEL, message);
        }
    }
}

impl Service for Server {
    /// Only a client with a session sends large messages.
    fn admits(&self, front: &[u8]) -> bool {
        Header::read(&mut BinaryDeserializer::from_peer(front))
            .is_ok_and(|header| self.session(&header.connection_id).is_some())
    }

    /// `QuackServer::HandleMessage`.
    fn handle(&self, message: &[u8], client: IpAddr) -> Reply {
        let started = Instant::now();
        let instance = self.instance.upgrade();
        let outcome = match &instance {
            None => Err(Error::invalid_input("Database was closed")),
            Some(instance) => {
                let mut received = Received::default();
                let outcome = self.dispatch(instance, message, &mut received);
                if instance.log_manager.global_should_log(log::NAME, log::LEVEL) {
                    received.log(instance, client, started, &outcome);
                }
                outcome
            }
        };
        outcome.unwrap_or_else(|error| {
            let response = ErrorResponse {
                error,
                must_invalidate: instance.is_none_or(|instance| instance.validity.invalidated().is_some()),
            };
            Reply::Owned(response.encode().unwrap_or_default())
        })
    }
}
