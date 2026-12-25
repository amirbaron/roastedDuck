//! How requests get to a service. The engine can put its own HTTP layer in place of the client
//! here, which logs requests and follows its HTTP settings.

use std::error::Error;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use aws_smithy_async::rt::sleep::TokioSleep;
use aws_smithy_http_client::{Connector, tls};
use aws_smithy_runtime_api::client::http::{HttpConnector, HttpConnectorSettings, SharedHttpConnector};
use aws_smithy_runtime_api::client::result::ConnectorError;
use aws_smithy_types::body::SdkBody;
use aws_smithy_types::byte_stream::ByteStream;
use tokio::runtime::Runtime;

#[derive(Debug)]
pub struct HttpRequest {
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Why a request has no answer.
#[derive(Debug)]
pub enum SendError {
    /// What happened to the connection.
    Failed(String),
    /// The query was cancelled.
    Interrupted,
}

pub trait Transport: Send + Sync {
    /// Sends one request once. An answer with an error status is an answer.
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, SendError>;

    /// Waits before another attempt.
    fn sleep(&self, duration: Duration) -> Result<(), SendError>;
}

/// The times after which the SDK gives up on a server that does not answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
const READ_TIMEOUT: Duration = Duration::from_secs(3);

/// How often a waiting client looks whether its query was cancelled.
const INTERRUPT_CHECK: Duration = Duration::from_millis(10);

/// A client of its own, apart from the engine's HTTP settings. Like the SDK's, it uses no proxy.
#[derive(Debug)]
pub struct DirectTransport {
    /// Those not in use. Each thread that sends takes one, or makes one.
    idle: Mutex<Vec<EventLoop>>,
    interrupted: Option<Arc<AtomicBool>>,
}

/// An event loop, and the open connections that only live on it.
#[derive(Debug)]
struct EventLoop {
    runtime: Option<Runtime>,
    connector: SharedHttpConnector,
}

impl EventLoop {
    fn new() -> std::io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()?;
        let connector = Connector::builder()
            .connector_settings(
                HttpConnectorSettings::builder()
                    .connect_timeout(CONNECT_TIMEOUT)
                    .read_timeout(READ_TIMEOUT)
                    .build(),
            )
            .sleep_impl(TokioSleep::new())
            .tls_provider(tls::Provider::Rustls(tls::rustls_provider::CryptoMode::Ring))
            .build();
        Ok(Self {
            runtime: Some(runtime),
            connector: SharedHttpConnector::new(connector),
        })
    }
}

impl Drop for EventLoop {
    fn drop(&mut self) {
        // Waiting for the loop's end is not allowed on a thread of an application's own loop.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

impl DirectTransport {
    pub const fn new(interrupted: Option<Arc<AtomicBool>>) -> Self {
        Self {
            idle: Mutex::new(Vec::new()),
            interrupted,
        }
    }

    /// Runs a future to its end, or until the query is cancelled.
    fn run<T: Send>(
        &self,
        work: impl AsyncFnOnce(&SharedHttpConnector) -> Result<T, SendError> + Send,
    ) -> Result<T, SendError> {
        // The caller may be an application that runs on Tokio itself, where a second event loop
        // on the same thread is not allowed.
        if tokio::runtime::Handle::try_current().is_ok() {
            return std::thread::scope(|scope| scope.spawn(|| self.run(work)).join())
                .unwrap_or_else(|_| Err(SendError::Failed("The AWS client panicked".to_owned())));
        }
        let failed = |error: std::io::Error| SendError::Failed(error.to_string());
        let idle = || self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        let free = idle().pop();
        let events = free.map_or_else(EventLoop::new, Ok).map_err(failed)?;
        let Some(runtime) = &events.runtime else {
            return Err(SendError::Failed("The AWS client has no event loop".to_owned()));
        };
        let result = runtime.block_on(async {
            tokio::select! {
                result = work(&events.connector) => result,
                () = self.until_interrupted() => Err(SendError::Interrupted),
            }
        });
        idle().push(events);
        result
    }

    async fn until_interrupted(&self) {
        let Some(interrupted) = &self.interrupted else {
            return std::future::pending().await;
        };
        while !interrupted.load(Ordering::Acquire) {
            tokio::time::sleep(INTERRUPT_CHECK).await;
        }
    }

    async fn exchange(
        connector: &SharedHttpConnector,
        request: &HttpRequest,
    ) -> Result<HttpResponse, SendError> {
        let invalid = |error: &dyn std::fmt::Display| SendError::Failed(format!("Invalid request: {error}"));
        let mut message = aws_smithy_runtime_api::http::Request::new(SdkBody::from(request.body.clone()));
        message
            .set_method(request.method)
            .map_err(|error| invalid(&error))?;
        message
            .set_uri(request.url.as_str())
            .map_err(|error| invalid(&error))?;
        for (name, value) in &request.headers {
            message
                .headers_mut()
                .try_insert(name.clone(), value.clone())
                .map_err(|error| invalid(&error))?;
        }
        let response = connector
            .call(message)
            .await
            .map_err(|error| SendError::Failed(describe(&error)))?;
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect();
        let mut stream = ByteStream::new(response.into_body());
        let mut body = Vec::new();
        loop {
            match tokio::time::timeout(READ_TIMEOUT, stream.next()).await {
                Ok(Some(Ok(part))) => body.extend_from_slice(&part),
                Ok(None) => break,
                Ok(Some(Err(error))) => {
                    return Err(SendError::Failed(format!(
                        "curlCode: 56, Failure when receiving data from the peer; Details: {}",
                        innermost(&error)
                    )));
                }
                Err(_) => return Err(SendError::Failed(TIMEOUT.to_owned())),
            }
        }
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

impl Transport for DirectTransport {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, SendError> {
        self.run(async |connector| Self::exchange(connector, request).await)
    }

    fn sleep(&self, duration: Duration) -> Result<(), SendError> {
        self.run(async |_| {
            tokio::time::sleep(duration).await;
            Ok(())
        })
    }
}

const TIMEOUT: &str = "curlCode: 28, Timeout was reached";

fn innermost<'a>(error: &'a (dyn Error + 'static)) -> &'a (dyn Error + 'static) {
    let mut error = error;
    while let Some(source) = error.source() {
        error = source;
    }
    error
}

/// A failed connection in the words of the SDK, which are curl's.
fn describe(error: &ConnectorError) -> String {
    if error.is_timeout() {
        return TIMEOUT.to_owned();
    }
    let mut problem = "56, Failure when receiving data from the peer";
    let mut next: Option<&(dyn Error + 'static)> = Some(error);
    while let Some(error) = next {
        let text = error.to_string();
        if text.starts_with("dns error") {
            problem = "6, Could not resolve hostname";
        } else if text.contains("certificate") {
            problem = "60, SSL peer certificate or SSH remote key was not OK";
        } else if text.starts_with("tcp connect error") {
            problem = "7, Could not connect to server";
        } else {
            next = error.source();
            continue;
        }
        break;
    }
    format!("curlCode: {problem}; Details: {}", innermost(error))
}
