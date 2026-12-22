//! A small client for the control-plane calls of the AWS functions. Signing, retries and the
//! texts of errors follow the AWS SDK for C++ that DuckDB's extension uses: the texts end up in
//! the errors and in the `error` columns of the functions.

mod checksum;
pub mod cloudformation;
mod configuration;
mod endpoint;
mod error;
mod error_codes;
pub mod rds;
pub mod redshift;
pub mod s3;
pub mod s3tables;
mod sign;
#[cfg(test)]
mod tests;
mod time;
mod transport;
mod xml;

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime};

pub use configuration::Configuration;
pub use error::{ApiError, CallError};
pub use time::{Timestamp, seconds_since_epoch};
pub use transport::{DirectTransport, HttpRequest, HttpResponse, SendError, Transport};

use crate::Credentials;

/// How a service encodes its answers and errors.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Protocol {
    Xml,
    Json,
}

/// One AWS service.
struct Service {
    /// The name in signatures.
    signing_name: &'static str,
    /// The host name's first label.
    host_label: &'static str,
    /// The service id, as the names of its endpoint settings derive from it.
    id: &'static str,
    api_version: &'static str,
    protocol: Protocol,
    /// Error codes of this service beyond the common ones, and whether a retry can help.
    errors: &'static [(&'static str, bool)],
}

impl Service {
    fn is_s3(&self) -> bool {
        self.signing_name == "s3"
    }
}

/// One request to a service, before it is signed.
struct Call<'a> {
    method: &'static str,
    /// The scheme, host and path of the endpoint.
    endpoint: &'a str,
    /// Starts with a slash; escaped.
    path: &'a str,
    /// Escaped; empty without parameters.
    query: &'a str,
    content_type: &'static str,
    /// The action, where the path does not say it.
    target: Option<String>,
    body: Vec<u8>,
    /// Whether the service wants a checksum of the body.
    checksum: bool,
}

/// How a client that is not signed in yet reaches the services.
#[derive(Clone)]
pub struct Access {
    pub transport: Arc<dyn Transport>,
    pub credentials: Credentials,
    pub configuration: Arc<Configuration>,
    pub user_agent: Arc<str>,
}

impl std::fmt::Debug for Access {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Access").finish_non_exhaustive()
    }
}

/// A caller in one region.
#[derive(Debug)]
struct Client {
    access: Access,
    region: String,
    /// The server's clock minus ours, in seconds, once an answer showed that they disagree.
    clock_skew: AtomicI64,
}

/// A difference between the clocks from which on a signature counts as out of date.
const MAX_CLOCK_SKEW: i64 = 4 * 60;

impl Client {
    fn new(access: &Access, region: &str) -> Self {
        Self {
            access: access.clone(),
            region: region.to_owned(),
            clock_skew: AtomicI64::new(0),
        }
    }

    /// Sends a call until it is answered, or until another attempt cannot help.
    fn send(&self, service: &Service, call: &Call<'_>) -> Result<HttpResponse, CallError> {
        let retries = &self.access.configuration.retries;
        let invocation = uuid::Uuid::new_v4().to_string();
        let mut attempt = 1;
        loop {
            let skew = self.clock_skew.load(Ordering::Relaxed);
            let now = seconds_since_epoch(SystemTime::now());
            let request = self.signed(service, call, &invocation, attempt, now + skew)?;
            let error = match self.access.transport.send(&request) {
                Ok(response) if (200..300).contains(&response.status) && !holds_error(service, &response) => {
                    return Ok(response);
                }
                Ok(response) => ApiError::from_response(service, response),
                Err(SendError::Interrupted) => return Err(CallError::Interrupted),
                Err(SendError::Failed(message)) => ApiError::unanswered(message),
            };
            let skewed = self.adjust_clock(&error, now + skew, now);
            if attempt > retries.maximum || !(error.retryable || skewed) {
                return Err(CallError::Failed(error));
            }
            if !skewed {
                self.access
                    .transport
                    .sleep(retries.delay(attempt - 1))
                    .map_err(|_| CallError::Interrupted)?;
            }
            attempt += 1;
        }
    }

    /// Takes over the server's time if the refused signature was too far from it.
    fn adjust_clock(&self, error: &ApiError, signed_at: i64, now: i64) -> bool {
        let Some(server) = error.header("date").and_then(time::parse_http_date) else {
            return false;
        };
        if (server - signed_at).abs() < MAX_CLOCK_SKEW {
            return false;
        }
        self.clock_skew.store(server - now, Ordering::Relaxed);
        true
    }

    fn signed(
        &self,
        service: &Service,
        call: &Call<'_>,
        invocation: &str,
        attempt: u32,
        time: i64,
    ) -> Result<HttpRequest, CallError> {
        let mut url = format!("{}{}", call.endpoint, call.path);
        if !call.query.is_empty() {
            let _ = write!(url, "?{}", call.query);
        }
        let mut progress = format!("attempt={attempt}");
        if attempt > 1 {
            let _ = write!(
                progress,
                "; max={}",
                self.access.configuration.retries.maximum + 1
            );
        }
        let mut headers = vec![
            ("host".to_owned(), endpoint::authority(call.endpoint).to_owned()),
            ("content-type".to_owned(), call.content_type.to_owned()),
            ("amz-sdk-invocation-id".to_owned(), invocation.to_owned()),
            ("amz-sdk-request".to_owned(), progress),
            ("x-amz-api-version".to_owned(), service.api_version.to_owned()),
        ];
        if !call.body.is_empty() || call.method == "PUT" {
            headers.push(("content-length".to_owned(), call.body.len().to_string()));
        }
        if let Some(target) = &call.target {
            headers.push(("x-amz-target".to_owned(), target.clone()));
        }
        if call.checksum {
            headers.push((
                "x-amz-checksum-crc64nvme".to_owned(),
                checksum::crc64nvme(&call.body),
            ));
        }
        let mut request = HttpRequest {
            method: call.method,
            url,
            headers,
            body: call.body.clone(),
        };
        sign::sign(
            &mut request,
            &self.access.credentials,
            service,
            &self.region,
            SystemTime::UNIX_EPOCH + Duration::from_secs(time.max(0).unsigned_abs()),
        )
        .map_err(|message| CallError::Failed(ApiError::local(message)))?;
        // A signature covers the headers that say something about the request, not this one.
        request
            .headers
            .push(("user-agent".to_owned(), self.access.user_agent.to_string()));
        Ok(request)
    }

    /// Sends a call whose answer is an XML document. An empty answer is an empty document.
    fn send_xml(
        &self,
        service: &Service,
        call: &Call<'_>,
    ) -> Result<(xml::Element, HttpResponse), CallError> {
        let response = self.send(service, call)?;
        if response.body.is_empty() {
            return Ok((xml::Element::default(), response));
        }
        let document = xml::parse(&response.body)
            .map_err(|message| ApiError::named_locally("Xml Parse Error", message))?;
        Ok((document, response))
    }

    /// Sends a call whose answer is a JSON object. An empty answer is an empty object.
    fn send_json(&self, service: &Service, call: &Call<'_>) -> Result<serde_json::Value, CallError> {
        let response = self.send(service, call)?;
        if response.body.is_empty() {
            return Ok(serde_json::Value::Null);
        }
        serde_json::from_slice(&response.body).map_err(|_| {
            let message = "Failed to parse JSON response".to_owned();
            ApiError::named_locally("Json Parser Error", message).into()
        })
    }

    /// Sends an action of a service with the query protocol: its parameters are a form.
    fn send_query(
        &self,
        service: &Service,
        action: &str,
        parameters: &[(String, &str)],
    ) -> Result<xml::Element, CallError> {
        let endpoint = self.access.configuration.endpoint(service, &self.region)?;
        let mut body = format!("Action={action}&");
        for (name, value) in parameters {
            let _ = write!(body, "{name}={}&", escape(value));
        }
        let _ = write!(body, "Version={}", service.api_version);
        let (document, _) = self.send_xml(
            service,
            &Call {
                method: "POST",
                endpoint: &endpoint,
                path: "/",
                query: "",
                content_type: "application/x-www-form-urlencoded",
                target: None,
                body: body.into_bytes(),
                checksum: false,
            },
        )?;
        let result = format!("{action}Result");
        Ok(if document.name == result {
            document
        } else {
            document.child(&result).cloned().unwrap_or_default()
        })
    }
}

/// S3 can fail after it has begun an answer with a good status.
fn holds_error(service: &Service, response: &HttpResponse) -> bool {
    service.is_s3() && xml::parse(&response.body).is_ok_and(|document| document.name == "Error")
}

/// A port of an answer; zero if it is no number.
fn port(text: &str) -> i32 {
    text.trim().parse().unwrap_or_default()
}

/// Escapes all bytes but the unreserved ones of a URI.
fn escape(value: &str) -> String {
    escape_except(value, b"")
}

/// Escapes a segment of a path. A colon, as in an ARN, can stay.
fn escape_segment(value: &str) -> String {
    escape_except(value, b":")
}

fn escape_except(value: &str, keep: &[u8]) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) || keep.contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}
