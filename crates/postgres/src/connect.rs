//! The way to a server: the hosts of the connection string and their addresses are tried in
//! turn, as libpq does. If none works, the error has a line for each.
use crate::config::Parameters;
use crate::error::{CLOSED, connection_error, refusal_message};
use crate::transport::Transport;
use crate::{Driver, Session, oauth, tls};
use rand::seq::SliceRandom as _;
use roastedduck_common::Result;
use std::net::{IpAddr, ToSocketAddrs as _};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio_postgres::config::SslMode;

/// Why an attempt failed, and where to go on.
struct Failure {
    message: String,
    next: Next,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Next {
    /// The next address of the host, then the next host.
    Address,
    Host,
    /// Once more, with or without TLS.
    OtherEncryption,
    Stop,
}

/// One host of the connection string.
struct Host<'a> {
    name: &'a str,
    /// Its address, which the user can give so that the name is not looked up.
    address: &'a str,
    port: u16,
}

enum Target<'a> {
    Socket(&'a str),
    Address(IpAddr),
}

/// What `target_session_attrs` asks of a server.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wanted {
    Any,
    ReadWrite,
    ReadOnly,
    Primary,
    Standby,
}

pub(crate) fn connect(driver: &Driver, parameters: &Parameters) -> Result<Session> {
    let config = parameters.wire_config()?;
    let names = parameters.get("host").unwrap_or_default();
    let addresses = parameters.get("hostaddr").unwrap_or_default();
    let mut hosts = hosts(names, addresses, parameters.get("port").unwrap_or_default())?;
    let is_random = parameters.get("load_balance_hosts") == Some("random");
    if is_random {
        hosts.shuffle(&mut rand::rng());
    }
    let passes: &[Wanted] = match parameters.get("target_session_attrs") {
        None | Some("" | "any") => &[Wanted::Any],
        Some("read-write") => &[Wanted::ReadWrite],
        Some("read-only") => &[Wanted::ReadOnly],
        Some("primary") => &[Wanted::Primary],
        Some("standby") => &[Wanted::Standby],
        Some("prefer-standby") => &[Wanted::Standby, Wanted::Any],
        Some(other) => return Err(invalid_value("target_session_attrs", other)),
    };
    let mut attempts = Attempts {
        driver,
        parameters,
        config,
        messages: String::new(),
    };
    for wanted in passes {
        for host in &hosts {
            match attempts.host(host, *wanted, is_random) {
                Ok(session) => return Ok(session),
                Err(Next::Stop) => return Err(connection_error(attempts.messages)),
                Err(_) => {}
            }
        }
    }
    Err(connection_error(attempts.messages))
}

pub(crate) fn invalid_value(option: &str, value: &str) -> roastedduck_common::Error {
    connection_error(format!("invalid {option} value: \"{value}\"\n"))
}

fn hosts<'a>(names: &'a str, addresses: &'a str, ports: &str) -> Result<Vec<Host<'a>>> {
    let list = |text: &'a str| {
        if text.is_empty() {
            Vec::new()
        } else {
            text.split(',').collect()
        }
    };
    let (names, addresses) = (list(names), list(addresses));
    let count = names.len().max(addresses.len()).max(1);
    if !addresses.is_empty() && !names.is_empty() && names.len() != addresses.len() {
        return Err(connection_error(format!(
            "could not match {} host names to {} hostaddr values\n",
            names.len(),
            addresses.len()
        )));
    }
    let ports: Vec<&str> = ports.split(',').map(str::trim).collect();
    if ports.len() != 1 && ports.len() != count {
        return Err(connection_error(format!(
            "could not match {} port numbers to {count} hosts\n",
            ports.len()
        )));
    }
    (0..count)
        .map(|index| {
            let port = ports.get(index).unwrap_or(&ports[0]);
            let number = if port.is_empty() {
                5432
            } else {
                port.parse::<i32>().map_err(|_| {
                    connection_error(format!(
                        "invalid integer value \"{port}\" for connection option \"port\"\n"
                    ))
                })?
            };
            let port = u16::try_from(number)
                .ok()
                .filter(|port| *port > 0)
                .ok_or_else(|| connection_error(format!("invalid port number: \"{port}\"\n")))?;
            Ok(Host {
                name: names.get(index).copied().unwrap_or_default(),
                address: addresses.get(index).copied().unwrap_or_default(),
                port,
            })
        })
        .collect()
}

impl<'a> Host<'a> {
    /// Its addresses, or why it has none.
    fn targets(&self) -> std::result::Result<Vec<Target<'a>>, String> {
        if !self.address.is_empty() {
            return match self.address.parse() {
                Ok(address) => Ok(vec![Target::Address(address)]),
                Err(_) => Err(format!(
                    "could not parse network address \"{}\": nodename nor servname provided, or not known\n",
                    self.address
                )),
            };
        }
        let name = if self.name.is_empty() {
            crate::config::DEFAULT_HOST
        } else {
            self.name
        };
        if name.starts_with(['/', '@']) {
            return Ok(vec![Target::Socket(name)]);
        }
        match (name, self.port).to_socket_addrs() {
            Ok(addresses) => Ok(addresses.map(|address| Target::Address(address.ip())).collect()),
            Err(error) => {
                let error = error.to_string();
                let reason = error
                    .strip_prefix("failed to lookup address information: ")
                    .unwrap_or(&error);
                Err(format!(
                    "could not translate host name \"{name}\" to address: {reason}\n"
                ))
            }
        }
    }

    /// The start of the line about an attempt.
    fn describe(&self, target: &Target<'_>) -> String {
        match target {
            Target::Socket(directory) => format!(
                "connection to server on socket \"{directory}/.s.PGSQL.{}\" failed: ",
                self.port
            ),
            Target::Address(address) => {
                let address = address.to_string();
                if self.address.is_empty() && self.name != address {
                    format!(
                        "connection to server at \"{}\" ({address}), port {} failed: ",
                        self.name, self.port
                    )
                } else {
                    format!(
                        "connection to server at \"{address}\", port {} failed: ",
                        self.port
                    )
                }
            }
        }
    }
}

struct Attempts<'a> {
    driver: &'a Driver,
    parameters: &'a Parameters,
    config: tokio_postgres::Config,
    messages: String,
}

impl Attempts<'_> {
    fn host(
        &mut self,
        host: &Host<'_>,
        wanted: Wanted,
        is_random: bool,
    ) -> std::result::Result<Session, Next> {
        let mut targets = match host.targets() {
            Ok(targets) => targets,
            Err(message) => {
                self.messages.push_str(&message);
                return Err(Next::Host);
            }
        };
        if is_random {
            targets.shuffle(&mut rand::rng());
        }
        for target in &targets {
            let modes: &[SslMode] = match (self.parameters.get("sslmode"), target) {
                // There is no TLS over a socket of this machine.
                (Some("disable"), _) | (_, Target::Socket(_)) => &[SslMode::Disable],
                (Some("allow"), _) => &[SslMode::Disable, SslMode::Require],
                (Some("prefer") | None, _) => &[SslMode::Prefer, SslMode::Disable],
                _ => &[SslMode::Require],
            };
            for (index, mode) in modes.iter().enumerate() {
                let result = self
                    .attempt(host, target, *mode)
                    .and_then(|session| suits(session, wanted));
                let failure = match result {
                    Ok(session) => return Ok(session),
                    Err(failure) => failure,
                };
                self.messages.push_str(&host.describe(target));
                self.messages.push_str(&failure.message);
                match failure.next {
                    Next::Address => break,
                    Next::OtherEncryption if index + 1 < modes.len() => {}
                    Next::OtherEncryption | Next::Stop => return Err(Next::Stop),
                    Next::Host => return Err(Next::Host),
                }
            }
        }
        Err(Next::Host)
    }

    fn attempt(
        &self,
        host: &Host<'_>,
        target: &Target<'_>,
        mode: SslMode,
    ) -> std::result::Result<Session, Failure> {
        let stop = |message| Failure {
            message,
            next: Next::Stop,
        };
        let parameters = self.parameters;
        let limit = timeout(parameters).map_err(stop)?;
        let mut config = self.config.clone();
        config.ssl_mode(mode);
        config.port(host.port);
        match target {
            Target::Socket(directory) => {
                config.host(*directory);
            }
            Target::Address(address) => {
                let name = if host.name.is_empty() {
                    address.to_string()
                } else {
                    host.name.to_owned()
                };
                config.host(name);
                config.hostaddr(*address);
            }
        }
        if let Some(password) = parameters.password(host.name, host.port) {
            config.password(password);
        }
        config.oauth_handler(oauth::handler(parameters));
        let connector = if mode == SslMode::Disable {
            None
        } else {
            let connector = tls::connector(parameters);
            Some(connector.map_err(|error| stop(line(&error.raw_message())))?)
        };
        // Without TLS from the start, there is another way: with it.
        let used = connector
            .as_ref()
            .map_or_else(|| Arc::new(AtomicBool::new(true)), tls::Connector::used);
        let established = self.driver.wait(async {
            let connection = async {
                if let Some(connector) = connector {
                    let (client, connection) = config.connect(connector).await?;
                    return Ok((client, connection.into_stream()));
                }
                let (client, connection) = config.connect(tokio_postgres::NoTls).await?;
                let (tokio_postgres::MaybeTlsStream::Raw(socket), read) = connection.into_stream();
                Ok((client, (tokio_postgres::MaybeTlsStream::Raw(socket), read)))
            };
            let connection = match limit {
                Some(limit) => tokio::time::timeout(limit, connection).await,
                None => Ok(connection.await),
            };
            let (client, (stream, read)) = match connection {
                Ok(connection) => connection.map_err(|error| {
                    let mut failure = failure(&error, host, target);
                    if failure.next == Next::OtherEncryption && !used.load(Ordering::Relaxed) {
                        failure.next = Next::Stop;
                    }
                    failure
                })?,
                Err(_) => {
                    return Err(Failure {
                        message: "timeout expired\n".into(),
                        next: Next::Address,
                    });
                }
            };
            // The socket belongs to the runtime until here.
            let transport = Transport::new(stream).map_err(|error| stop(line(&error.raw_message())))?;
            Ok(self
                .driver
                .wire(transport, &read, client.cancel_token(), parameters))
        });
        let wire = established.map_err(|error| stop(line(&error.raw_message())))??;
        Ok(Session::new(self.driver.clone(), wire, parameters.clone()))
    }
}

/// Whether a session is on a server of the wanted kind.
fn suits(session: Session, wanted: Wanted) -> std::result::Result<Session, Failure> {
    let other = |message: &str| {
        Err(Failure {
            message: message.into(),
            next: Next::Host,
        })
    };
    if wanted == Wanted::Any {
        return Ok(session);
    }
    let (is_standby, is_read_only) = match session.access() {
        Ok(access) => access,
        Err(error) => return other(&line(&error.raw_message())),
    };
    match wanted {
        Wanted::ReadWrite if is_standby || is_read_only => other("session is read-only\n"),
        Wanted::ReadOnly if !is_standby && !is_read_only => other("session is not read-only\n"),
        Wanted::Primary if is_standby => other("server is in hot standby mode\n"),
        Wanted::Standby if !is_standby => other("server is not in hot standby mode\n"),
        _ => Ok(session),
    }
}

/// How long an attempt can take.
fn timeout(parameters: &Parameters) -> std::result::Result<Option<Duration>, String> {
    let Some(text) = parameters.get("connect_timeout").filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    let seconds: i32 = text.trim().parse().map_err(|_| {
        format!("invalid integer value \"{text}\" for connection option \"connect_timeout\"\n")
    })?;
    // A second could be over at once, as libpq rounds.
    Ok(u64::try_from(seconds)
        .ok()
        .filter(|seconds| *seconds > 0)
        .map(|seconds| Duration::from_secs(seconds.max(2))))
}

fn line(message: &str) -> String {
    format!("{}\n", message.trim_end_matches('\n'))
}

/// The errors of the vendored driver in the words of libpq.
fn failure(error: &tokio_postgres::Error, host: &Host<'_>, target: &Target<'_>) -> Failure {
    use std::error::Error as _;
    if let Some(server) = error.as_db_error() {
        let code = server.code().code();
        return Failure {
            message: refusal_message(server),
            next: match code {
                // It starts or shuts down.
                "57P03" => Next::Host,
                // The rules for clients can depend on whether there is TLS.
                _ if code.starts_with("28") => Next::OtherEncryption,
                _ => Next::Stop,
            },
        };
    }
    let mut causes = Vec::new();
    let mut cause = error.source();
    while let Some(found) = cause {
        causes.push(found);
        cause = found.source();
    }
    let kind = error.to_string();
    let system = causes
        .iter()
        .find_map(|cause| cause.downcast_ref::<std::io::Error>());
    if kind == "error connecting to server"
        && let Some(system) = system
    {
        let hint = match target {
            Target::Socket(_) => "running locally and accepting connections on that socket",
            Target::Address(_) => "running on that host and accepting TCP/IP connections",
        };
        return Failure {
            message: format!("{}\n\tIs the server {hint}?\n", system_message(system)),
            next: Next::Address,
        };
    }
    let certificate = causes.iter().find_map(|cause| {
        let inner = cause
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::get_ref);
        inner
            .and_then(|inner| inner.downcast_ref::<rustls::Error>())
            .or_else(|| cause.downcast_ref())
    });
    if let Some(certificate) = certificate {
        return Failure {
            message: tls::error_message(certificate, host.name),
            next: Next::OtherEncryption,
        };
    }
    let reason = causes
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ");
    let message = match reason.as_str() {
        _ if error.is_closed() || (system.is_some() && kind != "authentication error") => CLOSED.to_owned(),
        "server does not support TLS" => "server does not support SSL, but SSL was required\n".into(),
        "password missing" => "fe_sendauth: no password supplied\n".into(),
        "" => line(&kind),
        reason => line(reason),
    };
    let next = if kind == "error performing TLS handshake" {
        Next::OtherEncryption
    } else {
        Next::Stop
    };
    Failure { message, next }
}

/// The text of an error of the operating system, without its number.
fn system_message(error: &std::io::Error) -> String {
    let text = error.to_string();
    match text.split_once(" (os error ") {
        Some((message, _)) => message.to_owned(),
        None => text,
    }
}
