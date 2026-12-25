//! A client's connection to a server (`QuackClientConnection`): the HTTP connections it sends
//! its messages over, and the heartbeat that keeps its session alive.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use roastedduck_common::{ByteString, Error, ErrorKind, Result};
use roastedduck_function::FunctionClient;
use roastedduck_function::cast::{CastFunctionSet, ValueCast};
use roastedduck_function::logging::{ClientLogger, LogScope};
use roastedduck_httpfs::{HttpLogger, Reply, Sent};
use roastedduck_planner::ClientContext;
use roastedduck_quack::http::client::{Endpoint, HttpClient, Limits, Observed, Proxy, pinned_tls};
use roastedduck_quack::message::{
    ConnectionRequest, ConnectionResponse, FetchRequest, FetchResponse, MessageType, PrepareRequest,
    PrepareResponse, QUACK_VERSION, Request, Response,
};
use roastedduck_quack::uri::QuackUri;
use roastedduck_types::{DataChunk, LogicalType, Value};

use super::log::{self, Record};
use super::secret::{self, Fallback};
use super::{INTERRUPT_INTERVAL, client_streams, settings};
use crate::database::DatabaseInstance;

/// A query may run for long before the server has an answer
/// (`HttpsQuackClient::HTTP_TIMEOUT_SECONDS`).
const REQUEST_TIMEOUT: Duration = Duration::from_hours(24);

/// How long the messages may take that only tidy up on the server.
const TIDY_TIMEOUT: Duration = Duration::from_secs(2);

/// Loads the catalog: queries of the client itself have no number.
pub(super) const INTERNAL_QUERY: i128 = 0;

const MIN_CLIENT_ID_BYTES: usize = 4;

/// Where to connect to, and as whom.
#[derive(Debug)]
pub(super) struct Target {
    pub uri: QuackUri,
    /// Without one, that of the secret for the address counts.
    pub token: Option<String>,
    pub client_id: String,
    pub heartbeat_timeout: u64,
}

/// The query a message is sent for. Threads of the client's own take it along, because they
/// run no query themselves.
#[derive(Clone, Debug, Default)]
pub(super) struct Caller {
    client: Option<Arc<FunctionClient>>,
    logger: Option<Arc<dyn ClientLogger>>,
    query_id: Option<u64>,
    /// How long the message may take that must go out even if the query was cancelled.
    patience: Option<Duration>,
    /// Set when nobody waits for the answers any more, although the query goes on.
    is_abandoned: Arc<AtomicBool>,
}

impl Caller {
    /// The query the thread works on.
    pub(super) fn current() -> Self {
        roastedduck_function::file_system::opener().map_or_else(Self::default, |client| Self::of(&client))
    }

    /// The query that `client` runs.
    pub(super) fn of(client: &Arc<FunctionClient>) -> Self {
        Self {
            logger: client.logger(),
            query_id: Some(client.query_id()),
            client: Some(Arc::clone(client)),
            ..Self::default()
        }
    }

    /// The same query, for a message that ends something at the server.
    pub(super) fn tidying(&self) -> Self {
        self.tidying_for(TIDY_TIMEOUT)
    }

    /// The same for a message that may take longer.
    pub(super) fn tidying_for(&self, patience: Duration) -> Self {
        Self {
            patience: Some(patience),
            ..self.clone()
        }
    }

    /// Fails once nobody waits for an answer.
    pub(super) fn check(&self) -> Result<()> {
        if self.patience.is_some() {
            return Ok(());
        }
        if self.is_abandoned.load(Ordering::Relaxed) {
            return Err(Error::new(ErrorKind::Interrupt, "Interrupted!"));
        }
        match &self.client {
            Some(client) => client.interrupt_check(),
            None => Ok(()),
        }
    }

    /// Ends the requests of all copies.
    pub(super) fn abandon(&self) {
        self.is_abandoned.store(true, Ordering::Relaxed);
    }

    pub(super) const fn query_id(&self) -> Option<u64> {
        self.query_id
    }

    /// The threads for requests besides those of the query.
    /// How many messages of the query may be on their way at a time.
    pub(super) fn async_threads(&self) -> usize {
        self.client.as_deref().map_or(1, async_threads)
    }

    /// The threads that work on the query.
    pub(super) fn threads(&self) -> usize {
        self.client
            .as_deref()
            .map_or(1, |client| settings::client_count(client, "threads"))
    }
}

/// What the connection shares with its heartbeat.
#[derive(Debug)]
struct Channel {
    endpoint: Arc<Endpoint>,
    id: String,
    /// The HTTP connections nobody uses. Each occupies one of the server's, so there are at
    /// most `max_idle`.
    idle: Mutex<Vec<HttpClient>>,
    max_idle: usize,
    database: Weak<DatabaseInstance>,
    /// The database of the server is unusable. Connecting again would only fail with the
    /// misleading "Authentication failed".
    is_server_invalidated: AtomicBool,
}

#[derive(Debug)]
pub(super) struct ClientConnection {
    channel: Arc<Channel>,
    heartbeat: Heartbeat,
    statements: Turns,
}

/// Lets one statement after another start. A new statement ends the last one at the server, even
/// one that nobody has had the answer of yet: threads that bind at the same time, such as those
/// that list the columns of views, would end each other's.
#[derive(Debug, Default)]
struct Turns {
    is_taken: Mutex<bool>,
    is_free: Condvar,
}

/// A turn, until it is dropped.
struct Turn<'a>(&'a Turns);

impl Turns {
    fn take(&self, caller: &Caller) -> Result<Turn<'_>> {
        let deadline = caller.patience.map(|patience| Instant::now() + patience);
        let mut is_taken = self.is_taken.lock().unwrap_or_else(PoisonError::into_inner);
        // What has to go out, such as a rollback, may end the statement that takes this long.
        while *is_taken && deadline.is_none_or(|deadline| Instant::now() < deadline) {
            caller.check()?;
            is_taken = self
                .is_free
                .wait_timeout(is_taken, INTERRUPT_INTERVAL)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        *is_taken = true;
        Ok(Turn(self))
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        *self.0.is_taken.lock().unwrap_or_else(PoisonError::into_inner) = false;
        self.0.is_free.notify_one();
    }
}

/// `QuackClient::ResolveClientId`.
pub(super) fn client_id(client: &FunctionClient, given: Option<&Value>) -> Result<String> {
    match given {
        Some(value) if value.is_null() => Err(Error::invalid_input("client_id cannot be null")),
        Some(value) => value.to_varchar(),
        None => settings::client_setting(client, settings::DEFAULT_CLIENT_ID)
            .map_or_else(|| Ok(String::new()), |value| value.to_varchar()),
    }
}

/// `QuackClient::ResolveHeartbeatTimeout`.
pub(super) fn heartbeat_timeout(client: &FunctionClient, given: Option<&Value>) -> Result<u64> {
    let given = match given {
        Some(value) => Some(
            value
                .try_cast_as(&CastFunctionSet::new(), &LogicalType::UBIGINT, false)
                .map_err(|error| Error::invalid_input(error.raw_message()))?,
        ),
        None => settings::client_setting(client, settings::DEFAULT_HEARTBEAT_TIMEOUT),
    };
    let seconds = given
        .and_then(|value| value.as_u64())
        .ok_or_else(|| Error::invalid_input("heartbeat_timeout cannot be null"))?;
    settings::check_heartbeat_timeout(seconds)
}

/// How the client reaches the server at `uri`. With a pinned certificate nothing of httpfs is
/// needed (`QuackClient::GetClient`).
fn endpoint(
    instance: &Arc<DatabaseInstance>,
    uri: QuackUri,
    headers: Vec<(String, String)>,
) -> Result<Endpoint> {
    if let Some(fingerprint) = uri.fingerprint().filter(|_| uri.ssl()) {
        return Ok(Endpoint {
            tls: Some(pinned_tls(fingerprint)?),
            proxy: None,
            headers,
            uri,
        });
    }
    let database = crate::Database::from_instance(&Arc::downgrade(instance))
        .ok_or_else(|| Error::invalid_input("Database was closed"))?;
    database.autoload_extension("httpfs")?;
    let parameters = Arc::new(roastedduck_httpfs::ConnectionParameters::current(&format!(
        "{}/quack",
        uri.http()
    ))?);
    let authorization = parameters.proxy_login().map(|(user, password)| {
        let mut text = b"Basic ".to_vec();
        roastedduck_types::blob::write_base64(format!("{user}:{password}").as_bytes(), &mut text);
        String::from_utf8_lossy(&text).into_owned()
    });
    let proxy = parameters.proxy().map(|(host, port)| Proxy {
        host: host.to_owned(),
        port,
        authorization,
    });
    let mut all_headers = parameters.headers().to_vec();
    all_headers.retain(|(name, _)| !headers.iter().any(|(own, _)| own.eq_ignore_ascii_case(name)));
    all_headers.extend(headers);
    let tls = uri.ssl().then(|| {
        Arc::new(move |host: &str| parameters.tls_session(host)) as roastedduck_quack::http::client::TlsSetup
    });
    Ok(Endpoint {
        tls,
        proxy,
        headers: all_headers,
        uri,
    })
}

impl ClientConnection {
    /// `QuackClient::ConnectToServer`.
    pub(super) fn connect(context: &ClientContext, target: Target) -> Result<Arc<Self>> {
        let Target {
            mut uri,
            token,
            client_id,
            heartbeat_timeout,
        } = target;
        if !client_id.is_empty() && client_id.len() < MIN_CLIENT_ID_BYTES {
            return Err(Error::invalid_input(format!(
                "client_id must be at least {MIN_CLIENT_ID_BYTES} characters long"
            )));
        }
        let instance = super::instance(context)?;
        // Scopes are compared as text, so the address must be written in its one form.
        let secret = secret::find(context, None, &uri.canonical(), Fallback::Matching)?;
        let mut token = token.filter(|token| !token.is_empty());
        let mut headers = Vec::new();
        if let Some(secret) = &secret {
            if token.is_none() {
                token = Some(secret::token(secret)?);
            }
            if uri.fingerprint().is_none()
                && let Some(fingerprint) = secret::ssl_fingerprint(secret)?
            {
                // A pinned certificate makes no sense without TLS.
                uri.set_fingerprint(&fingerprint)?;
                uri.set_ssl(true);
            }
            headers = secret::extra_headers(secret)?;
        }
        let token = token
            .filter(|token| !token.is_empty())
            .ok_or_else(|| Error::invalid_input("Could not find a Quack authentication token"))?;
        let mut channel = Channel {
            endpoint: Arc::new(endpoint(&instance, uri, headers)?),
            id: String::new(),
            idle: Mutex::default(),
            max_idle: async_threads(&context.function_client),
            database: Arc::downgrade(&instance),
            is_server_invalidated: AtomicBool::new(false),
        };
        let request = Request::Connect(ConnectionRequest::new(
            token,
            client_id,
            crate::extensions::platform().to_owned(),
            heartbeat_timeout,
        ));
        let (id, response) = channel.connect(&Caller::current(), &request)?;
        if response.quack_version != QUACK_VERSION {
            return Err(Error::new(
                ErrorKind::Io,
                format!(
                    "Incompatible Quack protocol version: server uses {}, client supports {QUACK_VERSION}",
                    response.quack_version
                ),
            ));
        }
        channel.id = id;
        let channel = Arc::new(channel);
        // From here on dropping the connection ends the session at the server.
        let heartbeat_timeout = settings::check_heartbeat_timeout(response.heartbeat_timeout_seconds)?;
        Ok(Arc::new(Self {
            heartbeat: Heartbeat::start(Arc::clone(&channel), heartbeat_timeout)?,
            statements: Turns::default(),
            channel,
        }))
    }

    pub(super) fn id(&self) -> &str {
        &self.channel.id
    }

    pub(super) fn uri(&self) -> &QuackUri {
        &self.channel.endpoint.uri
    }

    /// Fails if messages of this client's queries cannot go over the connection
    /// (`QuackClientConnection::GetClient`).
    pub(super) fn check_usable(&self, client: &FunctionClient) -> Result<()> {
        if self.channel.is_server_invalidated.load(Ordering::Relaxed) {
            return Err(Error::invalid_input(format!(
                "The Quack server at {} invalidated its database, so this attached database is gone with it. The \
                 server has to be restarted; DETACH and ATTACH again to use it afterwards.",
                self.uri().uri()
            )));
        }
        // A server in this process shares the attached databases with its clients. A statement
        // that it runs for a connection would wait for itself over the same connection.
        if client_streams::session_id(client).is_some_and(|session| session == self.channel.id) {
            return Err(Error::invalid_input(format!(
                "A statement cannot route back through its own connection (database {} is attached through the \
                 connection this statement runs for)",
                self.uri().uri()
            )));
        }
        Ok(())
    }

    /// Runs `sql` on the server, up to its first rows.
    pub(super) fn prepare(
        &self,
        caller: &Caller,
        request: PrepareRequest,
    ) -> Result<PrepareResponse<Vec<DataChunk>>> {
        let query_uuid = request.query_uuid;
        let _turn = self.statements.take(caller)?;
        let response = self.channel.request(caller, &Request::Prepare(request));
        if caller.check().is_err() {
            // The server does not know that nobody waits for the answer.
            self.cancel(caller, query_uuid);
        }
        match response? {
            Response::Prepared(response) => Ok(response),
            other => Err(unexpected(MessageType::PrepareResponse, &other)),
        }
    }

    /// The bytes that the rows of one statement may take while they wait here, as at the server.
    pub(super) fn stream_buffer_bytes(&self) -> u64 {
        let instance = self.channel.database.upgrade();
        instance.map_or(0, |instance| settings::stream_buffer_bytes(&instance))
    }

    pub(super) fn fetch(
        &self,
        caller: &Caller,
        request: FetchRequest,
    ) -> Result<FetchResponse<Vec<DataChunk>>> {
        match self.channel.request(caller, &Request::Fetch(request))? {
            Response::Fetched(response) => Ok(response),
            other => Err(Error::new(
                ErrorKind::Io,
                format!("Expected fetch_response, got {} instead", other.message_type()),
            )),
        }
    }

    /// Sends a message with rows, or the one that ends them.
    pub(super) fn send_data(&self, caller: &Caller, message: &[u8]) -> Result<()> {
        match self
            .channel
            .send(caller, MessageType::SendDataRequest, &[], message)?
        {
            Response::DataAccepted { .. } => Ok(()),
            other => Err(Error::new(
                ErrorKind::Io,
                format!(
                    "Expected send_data_response, got {} instead",
                    other.message_type()
                ),
            )),
        }
    }

    /// Tells the server that the client has the whole result.
    pub(super) fn acknowledge(&self, caller: &Caller, query_uuid: i128) -> Result<()> {
        self.expect_success(caller, &Request::Acknowledge { query_uuid })
    }

    /// Ends a query at the server that nobody waits for. That it fails makes no difference: the
    /// server ends the query with the next statement at the latest.
    pub(super) fn cancel(&self, caller: &Caller, query_uuid: i128) {
        let _ = self.expect_success(&caller.tidying(), &Request::Cancel { query_uuid });
    }

    /// Ends whatever the connection `id` of the same server runs.
    pub(super) fn cancel_other(&self, caller: &Caller, id: &str) -> Result<()> {
        let request = Request::Cancel {
            query_uuid: INTERNAL_QUERY,
        };
        let message = request.encode(id, caller.query_id)?;
        let response = self.channel.send(caller, request.message_type(), &[], &message)?;
        success(&response)
    }

    fn expect_success(&self, caller: &Caller, request: &Request) -> Result<()> {
        success(&self.channel.request(caller, request)?)
    }

    /// Runs `sql` for the client itself, and returns all rows
    /// (`QuackCatalog::ExecuteCommandInternal`).
    pub(super) fn execute(&self, caller: &Caller, sql: ByteString) -> Result<Vec<DataChunk>> {
        let first = self.prepare(
            caller,
            PrepareRequest {
                sql,
                query_uuid: INTERNAL_QUERY,
                inline_rows: None,
            },
        )?;
        let mut rows = first.rows;
        if first.needs_more_fetch {
            for batch_index in 1.. {
                let batch = self.fetch(
                    caller,
                    FetchRequest {
                        query_uuid: first.query_uuid,
                        batch_index,
                        ack_index: batch_index - 1,
                    },
                )?;
                if batch.rows.is_empty() {
                    break;
                }
                rows.extend(batch.rows);
            }
        }
        Ok(rows)
    }
}

impl Drop for ClientConnection {
    fn drop(&mut self) {
        self.heartbeat.stop();
        // The server notices without this message too, only later.
        let _ = self.expect_success(&Caller::default().tidying(), &Request::Disconnect);
    }
}

fn async_threads(client: &FunctionClient) -> usize {
    settings::client_count(client, "async_threads")
}

fn unexpected(expected: MessageType, response: &Response) -> Error {
    Error::new(
        ErrorKind::Io,
        format!(
            "Expected {expected} message, got {} instead",
            response.message_type()
        ),
    )
}

fn success(response: &Response) -> Result<()> {
    match response {
        Response::Success => Ok(()),
        other => Err(unexpected(MessageType::SuccessResponse, other)),
    }
}

impl Channel {
    fn idle(&self) -> MutexGuard<'_, Vec<HttpClient>> {
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn connect(&self, caller: &Caller, request: &Request) -> Result<(String, ConnectionResponse)> {
        let message = request.encode("", caller.query_id)?;
        let (header, response) = self.exchange(caller, request.message_type(), b"", &message)?;
        match response {
            Response::Connected(response) => Ok((header.connection_id, response)),
            other => Err(unexpected(MessageType::ConnectionResponse, &other)),
        }
    }

    fn request(&self, caller: &Caller, request: &Request) -> Result<Response> {
        let message = request.encode(&self.id, caller.query_id)?;
        let query = match request {
            Request::Prepare(prepare) => prepare.sql.as_bytes(),
            _ => &[],
        };
        self.send(caller, request.message_type(), query, &message)
    }

    fn send(
        &self,
        caller: &Caller,
        message_type: MessageType,
        query: &[u8],
        message: &[u8],
    ) -> Result<Response> {
        self.exchange(caller, message_type, query, message)
            .map(|(_, response)| response)
    }

    /// Sends a message and waits for the answer; an error of the server is returned as such
    /// (`HttpsQuackClient::RequestInternal`).
    fn exchange(
        &self,
        caller: &Caller,
        message_type: MessageType,
        query: &[u8],
        message: &[u8],
    ) -> Result<(roastedduck_quack::message::Header, Response)> {
        self.check_access()?;
        let idle = self.idle().pop();
        let mut http = idle.unwrap_or_else(|| HttpClient::new(Arc::clone(&self.endpoint)));
        let started = Instant::now();
        let http_logger = caller
            .client
            .as_ref()
            .and_then(|client| HttpLogger::of(client))
            .filter(HttpLogger::should_record);
        let log_http = http_logger
            .as_ref()
            .map(|logger| |request: Observed<'_>| self.log_http(logger, message.len(), &request));
        let answer = http.post(
            message,
            Limits {
                timeout: caller.patience.unwrap_or(REQUEST_TIMEOUT),
                // The server knows what it did for all others: batches have numbers.
                is_repeatable: message_type != MessageType::PrepareRequest,
                is_cancelled: &|| caller.check().is_err(),
                observer: log_http.as_ref().map(|log| log as &dyn Fn(Observed<'_>)),
            },
        );
        {
            let mut idle = self.idle();
            if idle.len() < self.max_idle {
                idle.push(http);
            }
        }
        let answer = match answer {
            // The query may have run out of time rather than been interrupted.
            Err(error) => return Err(caller.check().err().unwrap_or(error)),
            Ok(answer) => answer,
        };
        let (header, response) = Response::decode(&answer)?;
        self.log(caller, message_type, query, started, &response);
        match response {
            Response::Error(response) => {
                if response.must_invalidate && !self.id.is_empty() {
                    self.is_server_invalidated.store(true, Ordering::Relaxed);
                }
                Err(response.error)
            }
            response => Ok((header, response)),
        }
    }

    /// Asks the settings before every request, as they may have changed since the last one. A
    /// database that is gone has none: the only message then is the one that ends the session.
    fn check_access(&self) -> Result<()> {
        let Some(instance) = self.database.upgrade() else {
            return Ok(());
        };
        instance
            .verify_can_request(&self.url())
            .map_err(|error| Error::new(ErrorKind::Io, format!("Failed to send message: {error}")))
    }

    fn url(&self) -> String {
        format!("{}/quack", self.endpoint.uri.http())
    }

    /// Adds a request to the HTTP log, like those of httpfs.
    fn log_http(&self, logger: &HttpLogger, body_length: usize, request: &Observed<'_>) {
        let headers: Vec<_> = request.answer.map_or_else(
            |_| Vec::new(),
            |answer| {
                let headers = answer.headers.iter();
                headers
                    .map(|(name, value)| (name.clone(), value.clone().into_bytes()))
                    .collect()
            },
        );
        let failure = request.answer.err().map(|error| error.raw_message().into_owned());
        let reply = match request.answer {
            Ok(answer) => Reply::Answer {
                status: answer.status,
                reason: &answer.reason,
                headers: &headers,
            },
            Err(_) => Reply::Failure(failure.as_deref().unwrap_or_default()),
        };
        let sent = Sent {
            method: "POST",
            url: &self.url(),
            headers: &self.endpoint.headers,
            body_length,
            started: request.started,
            elapsed: request.clock.elapsed(),
        };
        logger.record(&sent, reply);
    }

    /// `QuackClient::LogRequest`. A row that cannot be written changes nothing.
    fn log(
        &self,
        caller: &Caller,
        message_type: MessageType,
        query: &[u8],
        started: Instant,
        response: &Response,
    ) {
        let instance = self.database.upgrade();
        let should_log = match (&caller.logger, &instance) {
            (Some(logger), _) => logger.should_log(LogScope::Connection, log::NAME, log::LEVEL),
            (None, Some(instance)) => instance.log_manager.global_should_log(log::NAME, log::LEVEL),
            (None, None) => false,
        };
        if !should_log {
            return;
        }
        let record = Record {
            message_type,
            connection_id: &self.id,
            client_id_hash: "",
            client_query_id: caller.query_id,
            query,
            server: &self.endpoint.uri.http(),
            duration_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
            response_type: response.message_type(),
            error: match response {
                Response::Error(response) => Some(&response.error),
                _ => None,
            },
            client_address: "",
        };
        let Ok(message) = record.message() else {
            return;
        };
        if let Some(logger) = &caller.logger {
            let _ = logger.write_log_bytes(LogScope::Connection, log::NAME, log::LEVEL, &message);
        } else if let Some(instance) = instance {
            instance.log_manager.log_global(log::NAME, log::LEVEL, message);
        }
    }
}

/// The thread that tells the server from time to time that the client is there
/// (`QuackPeriodicWorker`).
#[derive(Debug)]
struct Heartbeat {
    stop: Arc<Stop>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Debug, Default)]
struct Stop {
    is_stopped: Mutex<bool>,
    changed: Condvar,
}

impl Stop {
    /// Waits for `time`; returns whether the thread goes on.
    fn wait(&self, time: Duration) -> bool {
        let is_stopped = self.is_stopped.lock().unwrap_or_else(PoisonError::into_inner);
        let (is_stopped, _) = self
            .changed
            .wait_timeout_while(is_stopped, time, |is_stopped| !*is_stopped)
            .unwrap_or_else(PoisonError::into_inner);
        !*is_stopped
    }
}

impl Heartbeat {
    fn start(channel: Arc<Channel>, timeout_seconds: u64) -> Result<Self> {
        let stop = Arc::new(Stop::default());
        let thread = std::thread::Builder::new()
            .name("quack-heartbeat".to_owned())
            .spawn({
                let stop = Arc::clone(&stop);
                move || {
                    while stop.wait(heartbeat_interval(timeout_seconds)) {
                        // Bounded, so that it cannot hold up the end of the connection for
                        // long. A beat that fails is not the last.
                        let _ = channel.request(&Caller::default().tidying(), &Request::Heartbeat);
                    }
                }
            })
            .map_err(|error| {
                Error::new(
                    ErrorKind::Io,
                    format!("Failed to start the heartbeat of a Quack connection: {error}"),
                )
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }

    fn stop(&mut self) {
        *self
            .stop
            .is_stopped
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = true;
        self.stop.changed.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// About a third of the time after which the server gives the client up, but not the same for
/// all clients: they would all send at once.
fn heartbeat_interval(timeout_seconds: u64) -> Duration {
    let mut random = [0; 4];
    // Without a random number the interval is still a good one.
    let _ = roastedduck_crypto::generate_random_data(&mut random);
    let spread = f64::from(u32::from_le_bytes(random)) / f64::from(u32::MAX);
    Duration::from_secs(timeout_seconds).mul_f64((0.8 + 0.4 * spread) / 3.0)
}
