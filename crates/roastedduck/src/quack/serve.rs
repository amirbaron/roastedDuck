//! The servers of a database, and the functions that start, stop and list them
//! (`QuackStorageExtensionInfo`, `quack_serve`, ...).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::file_system;
use roastedduck_function::{TableFunction, TableFunctionBindInput, TableFunctionSet};
use roastedduck_quack::http::server::{HttpServer, Options, Service};
use roastedduck_quack::uri::QuackUri;
use roastedduck_quack::{keys, random};
use roastedduck_types::{LogicalType, Timestamp, Value};

use super::secret::{self, Fallback};
use super::server::Server;
use super::session::QueryState;
use super::{Action, action_function, client_context, instance, named_parameter, settings};
use crate::database::DatabaseInstance;

/// Where a server listens if nothing says so.
const DEFAULT_URI: &str = "quack:localhost";

/// How long requests may go on after `quack_stop`. One may be the request that stops the
/// server, and its client waits for the answer.
const STOP_PATIENCE: Duration = Duration::from_secs(5);

/// The shortest token of a server.
const MIN_TOKEN_BYTES: usize = 4;

/// A server that listens.
#[derive(Debug)]
struct RunningServer {
    uri: QuackUri,
    /// The fingerprint of its certificate, for HTTPS.
    fingerprint: Option<String>,
    http: HttpServer,
    server: Arc<Server>,
    sweeper: JoinHandle<()>,
}

/// The servers of a database, by address.
#[derive(Debug, Default)]
pub(crate) struct Servers(Mutex<Listening>);

#[derive(Debug, Default)]
struct Listening {
    servers: BTreeMap<String, RunningServer>,
    /// The threads that end the stopped servers.
    closing: Vec<JoinHandle<()>>,
    /// Set when the database closes.
    is_closed: bool,
}

impl RunningServer {
    /// Ends the sessions and all threads. Not for a thread of the server itself.
    fn close(self) {
        self.http.stop();
        self.server.close();
        self.http.close();
        let _ = self.sweeper.join();
    }
}

fn already_exists(key: &str) -> String {
    format!("Server already exists for {key}")
}

impl Servers {
    fn lock(&self) -> MutexGuard<'_, Listening> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Fails if a server listens at `uri`: a better message than that the port is in use.
    fn check_free(&self, uri: &QuackUri) -> Result<()> {
        let key = uri.canonical();
        if self.lock().servers.contains_key(&key) {
            return Err(Error::invalid_input(already_exists(&key)));
        }
        Ok(())
    }

    /// Adds a server that listens; returns its address (`CreateServer`).
    fn add(&self, server: RunningServer) -> Result<QuackUri> {
        let uri = server.uri.clone();
        let key = uri.canonical();
        let mut listening = self.lock();
        let refused = if listening.is_closed {
            "Database was closed".to_owned()
        } else if listening.servers.contains_key(&key) {
            already_exists(&key)
        } else {
            listening.servers.insert(key, server);
            return Ok(uri);
        };
        drop(listening);
        server.close();
        Err(Error::invalid_input(refused))
    }

    /// Stops the server at `uri`, if there is one (`StopServer`). Its port is free on return;
    /// what it still does ends in a thread of its own, because the request that stops a server
    /// may be one of its own.
    fn stop(&self, uri: &QuackUri) -> Result<bool> {
        let Some(server) = self.lock().servers.remove(&uri.canonical()) else {
            return Ok(false);
        };
        server.http.stop();
        let closer = std::thread::Builder::new()
            .name("quack-stop".to_owned())
            .spawn(move || {
                server.http.drain(STOP_PATIENCE);
                server.close();
            })
            .map_err(|error| {
                Error::new(
                    ErrorKind::Io,
                    format!("Failed to start a thread to stop the server: {error}"),
                )
            })?;
        let mut listening = self.lock();
        listening.closing.retain(|closer| !closer.is_finished());
        listening.closing.push(closer);
        Ok(true)
    }

    /// Ends every server and session, because the database closes.
    pub(crate) fn close(&self) {
        let (servers, closing) = {
            let mut listening = self.lock();
            listening.is_closed = true;
            (
                std::mem::take(&mut listening.servers),
                std::mem::take(&mut listening.closing),
            )
        };
        for server in servers.into_values() {
            server.close();
        }
        for closer in closing {
            let _ = closer.join();
        }
    }

    /// The rows of `quack_server_list()`.
    fn list(&self) -> Vec<Vec<Value>> {
        self.lock()
            .servers
            .values()
            .map(|running| {
                let uri = &running.uri;
                let flag = |value: bool| Value::varchar(if value { "true" } else { "false" });
                let mut info = vec![
                    (Value::varchar("ipv6"), flag(uri.is_ipv6())),
                    (Value::varchar("ssl"), flag(uri.ssl())),
                ];
                if let Some(fingerprint) = &running.fingerprint {
                    info.push((
                        Value::varchar("ssl_fingerprint"),
                        Value::varchar(fingerprint.as_str()),
                    ));
                }
                vec![
                    Value::varchar(uri.uri()),
                    Value::varchar(uri.http()),
                    Value::varchar(uri.host()),
                    Value::usmallint(uri.port()),
                    Value::ubigint(running.server.session_count() as u64),
                    Value::map(LogicalType::VARCHAR, LogicalType::VARCHAR, info),
                ]
            })
            .collect()
    }

    /// The rows of `quack_active_connections()`.
    fn connections(&self) -> Vec<Vec<Value>> {
        let servers: Vec<_> = self
            .lock()
            .servers
            .iter()
            .map(|(uri, running)| (uri.clone(), Arc::clone(&running.server)))
            .collect();
        let mut rows = Vec::new();
        for (uri, server) in servers {
            for session in server.snapshots() {
                rows.push(vec![
                    Value::varchar(uri.as_str()),
                    Value::varchar(session.connection_id),
                    Value::bytes(LogicalType::VARCHAR, &session.query),
                    Value::varchar(session.state.name()),
                    if session.client_id_hash.is_empty() {
                        Value::null(LogicalType::VARCHAR)
                    } else {
                        Value::varchar(session.client_id_hash)
                    },
                    session.cached_rows.map_or_else(
                        || Value::null(LogicalType::BIGINT),
                        |rows| Value::bigint(i64::try_from(rows).unwrap_or(i64::MAX)),
                    ),
                    if session.state == QueryState::Idle {
                        Value::null(LogicalType::TIMESTAMP)
                    } else {
                        Value::timestamp(Timestamp(session.started_micros))
                    },
                ]);
            }
        }
        rows
    }
}

/// The files of a certificate and its key.
#[derive(Clone, Debug)]
struct KeyFiles {
    certificate: PathBuf,
    key: PathBuf,
}

impl KeyFiles {
    fn in_directory(directory: &str) -> Self {
        let directory = PathBuf::from(directory);
        Self {
            certificate: directory.join("server.pem"),
            key: directory.join("private_key.pem"),
        }
    }

    /// Where the keys are that a server makes for itself (`GetDefaultCertificateDirectory`).
    fn default_directory() -> Result<String> {
        let directory = PathBuf::from(file_system::home_directory())
            .join(".duckdb")
            .join("extension_data")
            .join("quack")
            .to_string_lossy()
            .into_owned();
        file_system::create_directories(directory.as_bytes())?;
        Ok(directory)
    }

    fn check_access(&self) -> Result<()> {
        for file in [&self.certificate, &self.key] {
            file_system::verify_can_access_file(file.as_os_str().as_encoded_bytes())?;
        }
        Ok(())
    }

    fn generate(&self) -> Result<()> {
        keys::generate_key_pair(&self.certificate, &self.key, keys::DEFAULT_DAYS_VALID)
    }
}

/// What `quack_serve` is to start.
#[derive(Clone, Debug)]
struct ServeOptions {
    uri: QuackUri,
    token: String,
    /// Keep the token as the default secret.
    create_secret: bool,
    /// None for the keys the server makes for itself.
    key_files: Option<KeyFiles>,
}

fn flag(input: &TableFunctionBindInput<'_>, name: &str) -> Option<bool> {
    named_parameter(input, name).and_then(Value::as_bool)
}

/// The text of the first argument, the address of a server.
fn listen_uri(input: &TableFunctionBindInput<'_>) -> Result<Option<String>> {
    let Some(uri) = input.inputs.first() else {
        return Ok(None);
    };
    let uri = if uri.is_null() {
        String::new()
    } else {
        uri.to_varchar()?
    };
    if uri.is_empty() {
        return Err(Error::invalid_input("Invalid listen string specified"));
    }
    Ok(Some(uri))
}

/// `QuackServeBind`.
fn bind_serve(input: &TableFunctionBindInput<'_>) -> Result<ServeOptions> {
    let context = client_context(input, "quack_serve")?;
    let given_uri = listen_uri(input)?;
    let given_token = named_parameter(input, "token");
    let secret_name = named_parameter(input, "secret");
    if given_token.is_some() && secret_name.is_some() {
        return Err(Error::invalid_input(
            "Cannot specify both token and secret - the secret supplies the token",
        ));
    }
    let secret = match &given_uri {
        // Scopes are compared as text, so the address must be written in its one form.
        Some(uri) => {
            let path = QuackUri::parse(uri, false)?.canonical();
            secret::find(context, secret_name, &path, Fallback::Matching)?
        }
        None => secret::find(context, secret_name, DEFAULT_URI, Fallback::MatchingOrOnly)?,
    };
    let create_secret =
        flag(input, "create_secret_if_not_exists") == Some(true) && secret_name.is_none() && secret.is_none();
    let mut uri = match (&given_uri, &secret) {
        (Some(uri), _) => QuackUri::parse(uri, false)?,
        (None, Some(secret)) => match secret::endpoint(secret)? {
            Some(uri) => uri,
            None => QuackUri::parse(DEFAULT_URI, false)?,
        },
        (None, None) => QuackUri::parse(DEFAULT_URI, false)?,
    };
    // As for a client: plain HTTP on this machine, HTTPS elsewhere.
    let ssl = flag(input, "disable_ssl").map_or(!uri.is_local(), |disable| !disable);
    uri.set_ssl(ssl);
    if !uri.is_local() && flag(input, "allow_other_hostname") != Some(true) {
        return Err(Error::invalid_input(
            "Only localhost is allowed as a Quack RPC hostname by default, set allow_other_hostname=true to \
             override. We strongly recommend reverse-proxying the Quack RPC when making it publicly available.",
        ));
    }
    let key_files = bind_key_files(input, ssl)?;
    let token = match (given_token, &secret) {
        (Some(token), _) => token.to_varchar()?,
        (None, Some(secret)) => secret::token(secret)?,
        (None, None) => random::random_token()?,
    };
    if token.len() < MIN_TOKEN_BYTES {
        return Err(Error::invalid_input(format!(
            "Quack server token must be at least {MIN_TOKEN_BYTES} characters long"
        )));
    }
    Ok(ServeOptions {
        uri,
        token,
        create_secret,
        key_files,
    })
}

fn bind_key_files(input: &TableFunctionBindInput<'_>, ssl: bool) -> Result<Option<KeyFiles>> {
    let file = |name| {
        let value = named_parameter(input, name).filter(|value| !value.is_null());
        value.map(Value::to_varchar).transpose()
    };
    let (certificate, key) = match (file("ssl_cert_file")?, file("ssl_key_file")?) {
        (Some(certificate), Some(key)) => (certificate, key),
        (None, None) => return Ok(None),
        _ => {
            return Err(Error::invalid_input(
                "ssl_cert_file and ssl_key_file must be specified together",
            ));
        }
    };
    if !ssl {
        return Err(Error::invalid_input(
            "ssl_cert_file and ssl_key_file only apply when serving over HTTPS",
        ));
    }
    for file in [&certificate, &key] {
        file_system::verify_can_access_file(file)?;
        if file.is_empty() || !PathBuf::from(file_system::expand_path(file)).is_file() {
            return Err(Error::invalid_input(format!(
                "TLS file \"{file}\" does not exist"
            )));
        }
    }
    Ok(Some(KeyFiles {
        certificate: file_system::expand_path(&certificate).into(),
        key: file_system::expand_path(&key).into(),
    }))
}

/// Starts a server (`HttpQuackServer`); returns the address it listens at.
fn start(instance: &Arc<DatabaseInstance>, options: &ServeOptions) -> Result<QuackUri> {
    instance.quack_servers.check_free(&options.uri)?;
    let key_files = match &options.key_files {
        _ if !options.uri.ssl() => None,
        Some(files) => Some(files.clone()),
        None => {
            let files = KeyFiles::in_directory(&KeyFiles::default_directory()?);
            files.check_access()?;
            if !files.certificate.exists() || !files.key.exists() {
                files.generate()?;
            }
            Some(files)
        }
    };
    let fingerprint = key_files
        .as_ref()
        .map(|files| keys::file_fingerprint(&files.certificate))
        .transpose()?;
    let server = Arc::new(Server::new(Arc::downgrade(instance), options.token.clone())?);
    let http_options = Options {
        max_connections: settings::SERVER_MAX_CONNECTIONS.for_database(instance).max(1),
        keep_alive: Duration::from_secs(settings::SERVER_KEEP_ALIVE_TIMEOUT.for_database(instance).max(1)),
        // A message that does not fit into the memory of a query cannot be used.
        max_message_bytes: instance.env.buffer_manager.query_max_memory(),
        tls: key_files.map(|files| (files.certificate, files.key)),
    };
    let http = HttpServer::start(
        &options.uri,
        http_options,
        Arc::clone(&server) as Arc<dyn Service>,
    )?;
    let sweeper = std::thread::Builder::new()
        .name("quack-sweep".to_owned())
        .spawn({
            let server = Arc::clone(&server);
            move || server.sweep_until_closed()
        })
        .map_err(|error| {
            http.stop();
            Error::new(
                ErrorKind::Io,
                format!("Failed to start the DuckDB Quack RPC server: {error}"),
            )
        })?;
    let uri = if options.uri.port() == 0 {
        options.uri.clone().with_port(http.port())
    } else {
        options.uri.clone()
    };
    instance.quack_servers.add(RunningServer {
        uri,
        fingerprint,
        http,
        server,
        sweeper,
    })
}

fn upgrade(instance: &Weak<DatabaseInstance>) -> Result<Arc<DatabaseInstance>> {
    instance
        .upgrade()
        .ok_or_else(|| Error::invalid_input("Database was closed"))
}

fn serve_function(arguments: Vec<LogicalType>) -> TableFunction {
    let mut function = action_function(
        "quack_serve",
        arguments,
        || {
            vec![
                ("listen_uri", LogicalType::VARCHAR),
                ("listen_url", LogicalType::VARCHAR),
                ("auth_token", LogicalType::VARCHAR),
            ]
        },
        |input| {
            let options = bind_serve(input)?;
            let instance = Arc::downgrade(&instance(client_context(input, "quack_serve")?)?);
            Ok(Action(Box::new(move || {
                let instance = upgrade(&instance)?;
                let uri = start(&instance, &options)?;
                if options.create_secret {
                    // Only now: the token of a server that did not start is of no use.
                    secret::create_default(&instance, &options.token)?;
                }
                Ok(vec![vec![
                    Value::varchar(uri.uri()),
                    Value::varchar(uri.http()),
                    Value::varchar(options.token.as_str()),
                ]])
            })))
        },
    );
    function.named_parameters = vec![
        ("disable_ssl".into(), LogicalType::BOOLEAN),
        ("ssl_cert_file".into(), LogicalType::VARCHAR),
        ("ssl_key_file".into(), LogicalType::VARCHAR),
        ("allow_other_hostname".into(), LogicalType::BOOLEAN),
        ("token".into(), LogicalType::VARCHAR),
        ("secret".into(), LogicalType::VARCHAR),
        ("create_secret_if_not_exists".into(), LogicalType::BOOLEAN),
    ];
    function
}

pub(super) fn serve_functions() -> TableFunctionSet {
    let mut set = TableFunctionSet::new("quack_serve");
    set.add(serve_function(vec![LogicalType::VARCHAR]));
    set.add(serve_function(Vec::new()));
    set
}

pub(super) fn stop_function() -> TableFunction {
    action_function(
        "quack_stop",
        vec![LogicalType::VARCHAR],
        || vec![("status", LogicalType::VARCHAR)],
        |input| {
            let uri = listen_uri(input)?.ok_or_else(|| Error::internal("quack_stop without its argument"))?;
            // Whether it is HTTPS makes no difference to which server it is.
            let uri = QuackUri::parse(&uri, true)?;
            let instance = Arc::downgrade(&instance(client_context(input, "quack_stop")?)?);
            Ok(Action(Box::new(move || {
                let status = if upgrade(&instance)?.quack_servers.stop(&uri)? {
                    format!("Stopped listening on {}", uri.uri())
                } else {
                    format!("No server found listening on {}", uri.uri())
                };
                Ok(vec![vec![Value::varchar(status)]])
            })))
        },
    )
}

pub(super) fn list_function() -> TableFunction {
    action_function(
        "quack_server_list",
        Vec::new(),
        || {
            vec![
                ("listen_uri", LogicalType::VARCHAR),
                ("listen_url", LogicalType::VARCHAR),
                ("host", LogicalType::VARCHAR),
                ("port", LogicalType::USMALLINT),
                ("active_connections", LogicalType::UBIGINT),
                (
                    "info",
                    LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR),
                ),
            ]
        },
        |input| {
            let instance = Arc::downgrade(&instance(client_context(input, "quack_server_list")?)?);
            Ok(Action(Box::new(move || {
                Ok(upgrade(&instance)?.quack_servers.list())
            })))
        },
    )
}

pub(super) fn connections_function() -> TableFunction {
    action_function(
        "quack_active_connections",
        Vec::new(),
        || {
            vec![
                ("server_id", LogicalType::VARCHAR),
                ("connection_id", LogicalType::VARCHAR),
                ("query", LogicalType::VARCHAR),
                ("state", LogicalType::VARCHAR),
                ("client_id_hash", LogicalType::VARCHAR),
                ("cached_rows", LogicalType::BIGINT),
                ("query_started_at", LogicalType::TIMESTAMP),
            ]
        },
        |input| {
            let instance = Arc::downgrade(&instance(client_context(input, "quack_active_connections")?)?);
            Ok(Action(Box::new(move || {
                Ok(upgrade(&instance)?.quack_servers.connections())
            })))
        },
    )
}

/// `QuackGenerateKeysFun`.
fn generate_keys(directory: Option<&str>) -> Result<Vec<Value>> {
    let directory = match directory {
        Some(directory) => {
            file_system::create_directories(directory.as_bytes())?;
            directory.to_owned()
        }
        None => KeyFiles::default_directory()?,
    };
    let files = KeyFiles::in_directory(&directory);
    files.check_access()?;
    let exists = files.certificate.exists() || files.key.exists();
    let status = if exists {
        format!("Key file(s) exist in {directory} - remove to recreate them")
    } else {
        files.generate()?;
        format!("Key files generated in {directory}")
    };
    let fingerprint = if files.certificate.exists() {
        Value::varchar(keys::file_fingerprint(&files.certificate)?)
    } else {
        Value::null(LogicalType::VARCHAR)
    };
    let path = |path: &PathBuf| Value::varchar(path.to_string_lossy());
    Ok(vec![
        path(&files.certificate),
        path(&files.key),
        fingerprint,
        Value::varchar(status),
    ])
}

pub(super) fn generate_keys_function() -> TableFunction {
    let mut function = action_function(
        "quack_generate_keys",
        Vec::new(),
        || {
            ["cert_file", "key_file", "fingerprint", "status"]
                .map(|name| (name, LogicalType::VARCHAR))
                .into()
        },
        |input| {
            let directory = named_parameter(input, "directory").filter(|value| !value.is_null());
            let directory = directory.map(Value::to_varchar).transpose()?;
            if directory.as_ref().is_some_and(String::is_empty) {
                return Err(Error::invalid_input("Invalid certificate directory specified"));
            }
            Ok(Action(Box::new(move || {
                generate_keys(directory.as_deref()).map(|row| vec![row])
            })))
        },
    );
    function.named_parameters = vec![("directory".into(), LogicalType::VARCHAR)];
    function
}
