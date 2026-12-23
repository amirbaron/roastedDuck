//! Requests to S3 (`S3RequestExecutor`): what each operation sends, how it is signed, and how
//! it is corrected when the credentials have expired or the bucket is in another region.
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use ring::{digest, hmac};
use roastedduck_common::{Error, Result};
use roastedduck_types::Timestamp;
use ureq::http::Method;

use super::auth::{Auth, base64_md5};
use super::provider::{Kind, Provider, Signing, UploadPolicy};
use super::settings::LEGACY_URL_HINT;
use super::url::{self, ObjectUrl, encode_component};
use super::{SECRET_RESOLVER_KEY, SecretResolver, xml};
use crate::file::{Condition, Version};
use crate::io_error;
use crate::parameters::{Header, Parameters, has_header, set_header};
use crate::request::{Problem, Receiver, Request, Response, Session, status_error};
use crate::retry::{Budget, Decision};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Operation {
    Check,
    Read,
    Put,
    Delete,
    List,
    BulkDelete,
    InitiateUpload,
    UploadPart,
    CompleteUpload,
    AbortUpload,
}

impl Operation {
    fn method(self) -> Method {
        match self {
            Self::Check => Method::HEAD,
            Self::Read | Self::List => Method::GET,
            Self::Put | Self::UploadPart => Method::PUT,
            Self::Delete | Self::AbortUpload => Method::DELETE,
            Self::BulkDelete | Self::InitiateUpload | Self::CompleteUpload => Method::POST,
        }
    }

    fn is_for_bucket(self) -> bool {
        matches!(self, Self::List | Self::BulkDelete)
    }

    /// What it does with the file, for errors.
    fn verb(self) -> &'static str {
        match self {
            Self::Check => "checking",
            Self::Read => "reading",
            Self::Put | Self::UploadPart => "uploading to",
            Self::Delete => "deleting",
            Self::List => "listing",
            Self::BulkDelete => "bulk-deleting from",
            Self::InitiateUpload => "initializing multipart upload for",
            Self::CompleteUpload => "completing multipart upload for",
            Self::AbortUpload => "aborting multipart upload for",
        }
    }

    /// Whether a status that asks to try again is an answer like any other once the retries
    /// are used up. The answer then goes to the caller, and otherwise the request has failed.
    fn has_body(self) -> bool {
        matches!(self.method(), Method::PUT | Method::POST)
    }

    /// Whether a `400` that says `RequestTimeout` is worth another request.
    fn retries_timeouts(self) -> bool {
        self.method() != Method::POST
    }

    fn encrypts_with_kms(self) -> bool {
        matches!(self, Self::Put | Self::InitiateUpload)
    }

    fn encrypts_with_customer_key(self) -> bool {
        !matches!(
            self,
            Self::Delete | Self::List | Self::BulkDelete | Self::AbortUpload
        )
    }

    /// Whether the server asked for fewer requests.
    fn is_throttled(self, response: &Response) -> bool {
        let by_status = matches!(response.status, 429 | 503);
        let by_code = || {
            let failure = xml::parse_failure(&response.body);
            failure.is_some_and(|failure| matches!(failure.code.as_str(), "SlowDown" | "TooManyRequests"))
        };
        match self {
            // It may have started an upload unless the server says that it refused.
            Self::InitiateUpload => response.status >= 400 && by_code(),
            // Its failure can come with a status of success.
            Self::CompleteUpload => by_status || by_code(),
            _ => by_status || response.status >= 400 && by_code(),
        }
    }

    fn is_worth_another(self, response: &Response) -> bool {
        self.retries_timeouts() && is_request_timeout(response)
            || self == Self::CompleteUpload && is_passing(response)
    }
}

/// A `400` for a request whose body arrived too slowly.
pub(crate) fn is_request_timeout(response: &Response) -> bool {
    response.status == 400
        && xml::parse_failure(&response.body).is_some_and(|failure| failure.code == "RequestTimeout")
}

/// Whether the condition behind a failure passes (`IsRetryableReceivedResponse`).
pub(super) fn is_passing(response: &Response) -> bool {
    let code = |failure: xml::Failure| {
        matches!(
            failure.code.as_str(),
            "InternalError"
                | "OperationAborted"
                | "SlowDown"
                | "ServiceUnavailable"
                | "TooManyRequests"
                | "RequestTimeout"
        )
    };
    matches!(response.status, 429 | 500..=599) || xml::parse_failure(&response.body).is_some_and(code)
}

/// Whether credentials may have expired.
fn is_refused(response: &Response) -> bool {
    let expired = |failure: xml::Failure| {
        matches!(
            failure.code.as_str(),
            "ExpiredToken" | "InvalidToken" | "TokenRefreshRequired"
        )
    };
    match response.status {
        401 | 403 => true,
        400 => xml::parse_failure(&response.body).is_some_and(expired),
        _ => false,
    }
}

/// The region of the bucket when it is not that of `auth`.
fn region_of(response: &Response, auth: &Auth) -> Option<String> {
    if !matches!(response.status, 301 | 400) {
        return None;
    }
    let header = response
        .header("x-amz-bucket-region")
        .filter(|region| !region.is_empty());
    let region = match header {
        Some(region) => region.to_owned(),
        None => xml::parse_failure(&response.body)?.region,
    };
    (!region.is_empty() && region != auth.credentials.region).then_some(region)
}

/// One operation on an S3 URL.
#[derive(Debug)]
pub(crate) struct Call<'a> {
    pub operation: Operation,
    pub url: &'a str,
    /// The query parameters, not yet encoded.
    pub query: Vec<(&'a str, String)>,
    pub version: Option<&'a Version>,
    pub condition: Option<&'a Condition>,
    /// The offset and the length of what to read.
    pub range: Option<(u64, u64)>,
    pub body: &'a [u8],
    /// How many objects a bulk delete is about.
    pub keys: usize,
    /// What a warning about the region says was done, such as `Read S3 file`.
    pub notice: Option<&'static str>,
}

impl<'a> Call<'a> {
    pub(crate) fn new(operation: Operation, url: &'a str) -> Self {
        Self {
            operation,
            url,
            query: Vec::new(),
            version: None,
            condition: None,
            range: None,
            body: &[],
            keys: 0,
            notice: None,
        }
    }
}

/// What requests are made with. Another one takes its place when credentials are refreshed.
#[derive(Clone, Debug)]
pub(crate) struct Snapshot {
    pub parameters: Arc<Parameters>,
    pub auth: Arc<Auth>,
    /// Whether the region comes from an answer of the server.
    pub redirected: bool,
    /// How often the credentials were refreshed.
    generation: u64,
}

/// Sends the requests for one path.
#[derive(Debug)]
pub(crate) struct Requester {
    pub session: Session,
    /// The path that secrets are looked up for.
    path: String,
    snapshot: Mutex<Arc<Snapshot>>,
    /// `httpfs_enable_credential_refresh`.
    refreshes: bool,
    /// What an upload under way was planned for.
    upload_policy: Option<UploadPolicy>,
}

/// The answer to a call, and what it was asked with.
#[derive(Debug)]
pub(crate) struct Answer {
    pub response: Response,
    operation: Operation,
    pub display_url: String,
    auth: Arc<Auth>,
    pub throttled_retries: u64,
}

impl Answer {
    /// The error for an answer that is not the one hoped for.
    pub(crate) fn error(&self) -> Error {
        error_of(self.operation, &self.auth, &self.display_url, &self.response)
    }

    /// The answer, or the error of a request that has none.
    pub(crate) fn or_error(self) -> Result<Self> {
        Ok(Self {
            response: self.response.or_error()?,
            ..self
        })
    }
}

/// The settings of HTTP and the HTTP secret for `path`.
pub(super) fn parameters_of(path: &str) -> Result<Parameters> {
    let merges = super::flag("merge_http_secret_into_s3_request", true);
    let kinds = &["s3", "r2", "gcs", "aws", "http"][..if merges { 5 } else { 4 }];
    Parameters::with_secret_of(path, kinds)
}

impl Requester {
    pub(crate) fn new(path: &str, auth: Auth) -> Result<Self> {
        Ok(Self {
            session: Session::current(),
            path: path.to_owned(),
            snapshot: Mutex::new(Arc::new(Snapshot {
                parameters: Arc::new(parameters_of(path)?),
                auth: Arc::new(auth),
                redirected: false,
                generation: 0,
            })),
            refreshes: super::flag("httpfs_enable_credential_refresh", true),
            upload_policy: None,
        })
    }

    /// Keeps an upload to what `policy` allows, whatever a refresh finds.
    pub(super) fn for_upload(mut self, policy: UploadPolicy) -> Self {
        self.upload_policy = Some(policy);
        self
    }

    pub(crate) fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.snapshot.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub(crate) fn path(&self) -> &str {
        &self.path
    }

    /// The region, if the server had to say it.
    pub(crate) fn redirected_region(&self) -> Option<String> {
        let snapshot = self.snapshot();
        snapshot
            .redirected
            .then(|| snapshot.auth.credentials.region.clone())
    }

    /// Sends the next requests to `region`. Returns the region before, unless it is the same.
    pub(crate) fn use_region(&self, region: &str) -> Result<Option<String>> {
        let mut current = self.snapshot.lock().unwrap_or_else(PoisonError::into_inner);
        let previous = current.auth.credentials.region.clone();
        if previous == region {
            return Ok(None);
        }
        *current = Arc::new(Snapshot {
            auth: Arc::new(current.auth.with_region(region)?),
            redirected: true,
            ..Snapshot::clone(&current)
        });
        Ok(Some(previous))
    }

    /// Reads settings and secrets again; `None` when they are still those of `current`.
    fn reload(&self, current: &Snapshot) -> Result<Option<(Auth, Parameters)>> {
        let mut auth = Auth::resolve(&self.path, current.auth.reading())?;
        let region = &current.auth.credentials.region;
        if current.redirected && !region.is_empty() && auth.credentials.region != *region {
            auth = auth.with_region(region)?;
        }
        let parameters = parameters_of(&self.path)?;
        let changed = auth != *current.auth || !parameters.identifies_like(&current.parameters);
        Ok(changed.then_some((auth, parameters)))
    }

    /// Looks for newer credentials than those of `failed`, and tells whether there are any.
    fn refresh(&self, failed: &Snapshot) -> Result<bool> {
        let current = self.snapshot();
        if current.generation != failed.generation {
            return Ok(true);
        }
        let Some(client) = roastedduck_function::file_system::opener().filter(|_| self.refreshes) else {
            return Ok(false);
        };
        let mut fresh = self.reload(&current)?;
        if fresh.is_none() {
            // One request of the query refreshes the secret, the others wait and find it.
            let refresh = client
                .query_cache()
                .get_or_insert_with("httpfs.credential_refresh", Mutex::<()>::default);
            let _refresh = refresh.lock().unwrap_or_else(PoisonError::into_inner);
            fresh = self.reload(&current)?;
            if fresh.is_none() {
                let resolver = client
                    .object_cache()
                    .and_then(|cache| cache.get::<SecretResolver>(SECRET_RESOLVER_KEY));
                if resolver.map_or(Ok(false), |resolver| resolver.0.refresh(&self.path))? {
                    fresh = self.reload(&current)?;
                }
            }
        }
        let mut latest = self.snapshot.lock().unwrap_or_else(PoisonError::into_inner);
        if latest.generation != failed.generation {
            return Ok(true);
        }
        let Some((mut auth, parameters)) = fresh else {
            return Ok(false);
        };
        if latest.redirected {
            auth = auth.with_region(&latest.auth.credentials.region)?;
        }
        if self
            .upload_policy
            .is_some_and(|policy| policy != auth.provider.upload_policy())
        {
            return Err(io_error(
                "Cannot refresh credentials for an active S3 upload because the refreshed endpoint requires a different multipart upload policy",
            ));
        }
        *latest = Arc::new(Snapshot {
            parameters: Arc::new(latest.parameters.identified_by(parameters)),
            auth: Arc::new(auth),
            redirected: latest.redirected,
            generation: latest.generation + 1,
        });
        Ok(true)
    }

    pub(crate) fn run(&self, call: &Call<'_>, receiver: Option<&mut Receiver<'_>>) -> Result<Answer> {
        self.run_checked(call, receiver, |_| true)
    }

    /// Sends a request until it has an answer worth keeping. `accepts` can refuse a response as
    /// garbled, which is then asked for again over a new connection.
    pub(super) fn run_checked(
        &self,
        call: &Call<'_>,
        mut receiver: Option<&mut Receiver<'_>>,
        mut accepts: impl FnMut(&Response) -> bool,
    ) -> Result<Answer> {
        let operation = call.operation;
        let payload = Payload::of(operation, call.body);
        let mut budget = Budget::new(self.snapshot().parameters.retry);
        let mut answer = None;
        let (mut refreshed, mut redirected) = (false, false);
        budget.run(|budget| {
            loop {
                let snapshot = self.snapshot();
                let most = snapshot.auth.provider.most_deletes();
                if call.keys > most {
                    // The batch was made before the credentials were refreshed.
                    return Err(io_error(format!(
                        "Cannot send S3 bulk delete with {} keys because the current provider policy allows at most {most} keys per request",
                        call.keys
                    )));
                }
                let signed = Signed::new(call, &payload, &snapshot)?;
                let request = Request {
                    method: operation.method(),
                    url: &signed.url,
                    // Access to files is granted by their S3 path, unless the path itself
                    // says which host to ask.
                    access: (!snapshot.auth.url.endpoint_from_url).then_some(call.url),
                    headers: signed.headers,
                    body: call.body,
                };
                let response =
                    self.session
                        .send(&snapshot.parameters, &request, budget, receiver.as_deref_mut())?;
                if is_request_timeout(&response) {
                    self.session.invalidate_connections();
                }
                let answered = !matches!(response.problem, Some(Problem::Connection(_)));
                if answered && !refreshed && is_refused(&response) && self.refresh(&snapshot)? {
                    refreshed = true;
                    continue;
                }
                if answered
                    && !redirected
                    && let Some(region) = region_of(&response, &snapshot.auth)
                {
                    redirected = true;
                    if let Some(previous) = self.use_region(&region)? {
                        self.warn_about_region(call, &signed.display_url, &previous, &region)?;
                    }
                    continue;
                }
                let received = match response.problem {
                    None => true,
                    Some(Problem::Status) => operation.has_body(),
                    _ => false,
                };
                let mut decision = Decision::Finish;
                if received {
                    if operation.is_throttled(&response) {
                        decision = Decision::Throttled(response.header("retry-after").map(str::to_owned));
                    } else if operation.is_worth_another(&response) {
                        decision = Decision::Retry;
                    }
                    if !accepts(&response) {
                        self.session.invalidate_connections();
                        if decision == Decision::Finish {
                            decision = Decision::Retry;
                        }
                    }
                }
                answer = Some(Answer {
                    response,
                    operation,
                    display_url: signed.display_url,
                    auth: Arc::clone(&snapshot.auth),
                    throttled_retries: 0,
                });
                return Ok(decision);
            }
        })?;
        let answer = answer.ok_or_else(|| Error::internal("An S3 request was not sent"))?;
        Ok(Answer {
            throttled_retries: budget.throttled_retries(),
            ..answer
        })
    }

    fn warn_about_region(&self, call: &Call<'_>, url: &str, previous: &str, region: &str) -> Result<()> {
        let (Some(notice), Some(logger)) = (call.notice, &self.session.logger) else {
            return Ok(());
        };
        logger.warning(&format!(
            "{notice} \"{url}\" from incorrect region \"{previous}\" - retrying with updated region \"{region}\".\nConsider setting the S3 region to this explicitly to avoid extra round-trips."
        ))
    }

    /// The error for `response` to a read of this path.
    pub(super) fn read_error(&self, operation: Operation, response: &Response) -> Error {
        let auth = &self.snapshot().auth;
        error_of(operation, auth, url::display(&self.path, auth), response)
    }
}

fn error_of(operation: Operation, auth: &Auth, display_url: &str, response: &Response) -> Error {
    let mut details = String::new();
    if let Some(failure) = xml::parse_failure(&response.body).filter(|failure| !failure.code.is_empty()) {
        details.push_str("\n\n");
        details.push_str(&failure.code);
        if !failure.message.is_empty() {
            details.push_str(": ");
            details.push_str(&failure.message);
        }
        if failure.code == "InvalidAccessKeyId" && !failure.access_key_id.is_empty() {
            details.push_str("\nInvalid Access Key: \"");
            details.push_str(&failure.access_key_id);
            details.push('"');
        }
    }
    match response.status {
        400 => details.push_str(&auth.provider.bad_request_hint(auth)),
        401 | 403 => details.push_str(auth.provider.auth_hint(auth)),
        _ => {}
    }
    if !auth.url.parameters && !auth.url.compatibility && display_url.contains('?') {
        details.push_str(LEGACY_URL_HINT);
    }
    status_error(
        response,
        &operation.method(),
        operation.verb(),
        display_url,
        &details,
    )
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let digits = bytes.iter().flat_map(|byte| [byte >> 4, byte & 15]);
    digits
        .map(|digit| char::from(DIGITS[usize::from(digit)]))
        .collect()
}

fn sha256(bytes: &[u8]) -> String {
    hex(digest::digest(&digest::SHA256, bytes).as_ref())
}

/// What the headers say about the body of a request.
struct Payload {
    hash: String,
    content_type: &'static str,
    md5: String,
}

impl Payload {
    fn of(operation: Operation, body: &[u8]) -> Self {
        Self {
            hash: sha256(body),
            content_type: match operation {
                Operation::BulkDelete => "application/xml",
                _ if operation.has_body() => "application/octet-stream",
                _ => "",
            },
            md5: if operation == Operation::BulkDelete {
                base64_md5(body)
            } else {
                String::new()
            },
        }
    }
}

/// A request that is ready to be sent.
struct Signed {
    url: String,
    display_url: String,
    headers: Vec<Header>,
}

impl Signed {
    fn new(call: &Call<'_>, payload: &Payload, snapshot: &Snapshot) -> Result<Self> {
        let auth = &snapshot.auth;
        let object = ObjectUrl::parse(call.url, auth)?;
        let mut query: Vec<_> = call
            .query
            .iter()
            .map(|(name, value)| (encode_component(name), encode_component(value)))
            .collect();
        if let Some(version) = call.version.or(object.version.as_ref()) {
            if !matches!(call.operation, Operation::Check | Operation::Read) {
                return Err(Provider::refuse_version(version));
            }
            let (name, value) = auth.provider.version_query(version)?;
            query.push((name.to_owned(), encode_component(&value)));
        }
        query.sort();
        let query = query
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("&");
        let path = if call.operation.is_for_bucket() {
            &object.bucket_path
        } else {
            &object.path
        };
        let signer = Signer {
            operation: call.operation,
            auth,
            payload,
            host: &object.host,
            path,
            query: &query,
        };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(io_error)?;
        let mut headers = signer.headers(&snapshot.parameters, call.condition, now.as_secs())?;
        if let Some((offset, length)) = call.range {
            headers.push(("Range".into(), format!("bytes={offset}-{}", offset + length - 1)));
        }
        if let Some(Condition::ETag(etag)) = call.condition {
            headers.push(("If-Match".into(), etag.clone()));
        }
        Ok(Self {
            url: object.http_url(path, &query),
            display_url: url::display(call.url, auth).to_owned(),
            headers,
        })
    }
}

/// The headers that only this file system sets.
const OWN_HEADERS: [&str; 16] = [
    "Host",
    "Authorization",
    "Content-Length",
    "Content-Type",
    "Content-MD5",
    "Range",
    "If-Match",
    "x-amz-date",
    "x-amz-content-sha256",
    "x-amz-security-token",
    "x-amz-request-payer",
    "x-amz-server-side-encryption",
    "x-amz-server-side-encryption-aws-kms-key-id",
    "x-amz-server-side-encryption-customer-algorithm",
    "x-amz-server-side-encryption-customer-key",
    "x-amz-server-side-encryption-customer-key-md5",
];
const OWN_GCS_HEADERS: [&str; 2] = ["x-goog-user-project", "x-goog-if-generation-match"];

fn own_header(name: &str, kind: Kind) -> Option<&'static str> {
    let gcs = if kind == Kind::Gcs {
        &OWN_GCS_HEADERS[..]
    } else {
        &[]
    };
    OWN_HEADERS
        .iter()
        .chain(gcs)
        .find(|own| own.eq_ignore_ascii_case(name))
        .copied()
}

/// The headers the user configured, unless they are in the way of our own.
fn configured_headers(parameters: &Parameters, kind: Kind) -> Result<Vec<Header>> {
    let mut headers = parameters.extra_headers.clone();
    headers.sort_by_cached_key(|(name, _)| (name.to_ascii_lowercase(), name.clone()));
    for (index, (name, _)) in headers.iter().enumerate() {
        if let Some((previous, _)) = index.checked_sub(1).map(|index| &headers[index])
            && previous.eq_ignore_ascii_case(name)
        {
            return Err(Error::invalid_input(format!(
                "Configured S3 headers \"{previous}\" and \"{name}\" differ only by case"
            )));
        }
        if let Some(own) = own_header(name, kind) {
            return Err(Error::invalid_input(format!(
                "Configured S3 header \"{name}\" conflicts with HTTPFS-owned header \"{own}\""
            )));
        }
    }
    if !parameters.user_agent.is_empty() && !has_header(&headers, "User-Agent") {
        headers.push(("User-Agent".into(), parameters.user_agent.clone()));
    }
    Ok(headers)
}

struct Signer<'a> {
    operation: Operation,
    auth: &'a Auth,
    payload: &'a Payload,
    host: &'a str,
    path: &'a str,
    query: &'a str,
}

impl Signer<'_> {
    fn headers(
        &self,
        parameters: &Parameters,
        condition: Option<&Condition>,
        seconds: u64,
    ) -> Result<Vec<Header>> {
        let provider = &self.auth.provider;
        let gcs = provider.kind() == Kind::Gcs;
        let signing = provider.signing(self.auth);
        let options = &self.auth.options;
        let mut headers = configured_headers(parameters, provider.kind())?;
        // GCS refuses the condition in a request with a signature. The generation of the
        // answer is still compared.
        if let Some(Condition::Generation(generation)) = condition
            && signing != Signing::Signature
        {
            set_header(&mut headers, "x-goog-if-generation-match", generation.as_str());
        }
        if gcs && !options.user_project.is_empty() {
            set_header(&mut headers, "x-goog-user-project", options.user_project.as_str());
        }
        set_header(&mut headers, "Host", self.host);
        if signing == Signing::Anonymous {
            return Ok(headers);
        }
        if !self.payload.content_type.is_empty() {
            set_header(&mut headers, "Content-Type", self.payload.content_type);
        }
        if !self.payload.md5.is_empty() {
            set_header(&mut headers, "Content-MD5", self.payload.md5.as_str());
        }
        let credentials = &self.auth.credentials;
        if signing == Signing::Bearer {
            let token = format!("Bearer {}", credentials.bearer_token);
            set_header(&mut headers, "Authorization", token);
            return Ok(headers);
        }
        let time = Timestamp::try_from_epoch_seconds(i64::try_from(seconds).map_err(io_error)?)?;
        // 2026-12-22 07:30:00 becomes 20261222T073000Z.
        let mut time: String = time.to_string().replace(['-', ':'], "").replace(' ', "T");
        time.truncate(15);
        time.push('Z');
        set_header(&mut headers, "x-amz-date", time.as_str());
        set_header(&mut headers, "x-amz-content-sha256", self.payload.hash.as_str());
        if !credentials.session_token.is_empty() {
            set_header(
                &mut headers,
                "x-amz-security-token",
                credentials.session_token.as_str(),
            );
        }
        if !options.kms_key_id.is_empty() && self.operation.encrypts_with_kms() {
            const ENCRYPTION: &str = "x-amz-server-side-encryption";
            set_header(&mut headers, ENCRYPTION, "aws:kms");
            let name = format!("{ENCRYPTION}-aws-kms-key-id");
            set_header(&mut headers, name, options.kms_key_id.as_str());
        }
        if let Some(key) = options
            .customer_key
            .as_ref()
            .filter(|_| self.operation.encrypts_with_customer_key())
        {
            const CUSTOMER: &str = "x-amz-server-side-encryption-customer";
            set_header(&mut headers, format!("{CUSTOMER}-algorithm"), "AES256");
            set_header(&mut headers, format!("{CUSTOMER}-key"), key.key.as_str());
            set_header(&mut headers, format!("{CUSTOMER}-key-md5"), key.md5.as_str());
        }
        if options.requester_pays && !gcs {
            set_header(&mut headers, "x-amz-request-payer", "requester");
        }
        let authorization = self.authorization(&headers, &time);
        set_header(&mut headers, "Authorization", authorization);
        Ok(headers)
    }

    /// Signature version 4 of AWS.
    fn authorization(&self, headers: &[Header], time: &str) -> String {
        let kind = self.auth.provider.kind();
        let mut signed: Vec<_> = headers
            .iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value))
            .filter(|(name, _)| {
                matches!(name.as_str(), "host" | "content-md5" | "content-type")
                    || name.starts_with("x-amz-")
                    || name.starts_with("x-goog-")
            })
            .map(|(name, value)| {
                // The server joins white space before it checks the signature.
                let value = if own_header(&name, kind).is_some() {
                    value.clone()
                } else {
                    let words = value.split([' ', '\t']).filter(|word| !word.is_empty());
                    words.collect::<Vec<_>>().join(" ")
                };
                (name, value)
            })
            .collect();
        signed.sort();
        let names = signed
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>()
            .join(";");
        let lines: String = signed
            .iter()
            .flat_map(|(name, value)| [name.as_str(), ":", value.as_str(), "\n"])
            .collect();
        let request = format!(
            "{}\n{}\n{}\n{lines}\n{names}\n{}",
            self.operation.method(),
            self.path,
            self.query,
            self.payload.hash
        );
        let credentials = &self.auth.credentials;
        let date = &time[..8];
        let scope = format!("{date}/{}/s3/aws4_request", credentials.region);
        let text = format!(
            "AWS4-HMAC-SHA256\n{time}\n{scope}\n{}",
            sha256(request.as_bytes())
        );
        let sign =
            |key: &[u8], text: &str| hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), text.as_bytes());
        let mut key = sign(format!("AWS4{}", credentials.secret).as_bytes(), date);
        for part in [credentials.region.as_str(), "s3", "aws4_request"] {
            key = sign(key.as_ref(), part);
        }
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={names}, Signature={}",
            credentials.key_id,
            hex(sign(key.as_ref(), &text).as_ref())
        )
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::auth::{Config, CustomerKey};
    use super::super::provider::Route;
    use super::*;

    /// 2026-08-31 12:00:00.
    const NOON: u64 = 1_788_177_600;

    fn auth(scheme: &str, change: impl FnOnce(&mut Config)) -> Auth {
        let url = format!("{scheme}://bucket/key");
        let mut config = Config::new(Route::of(&url).unwrap());
        config.credentials.region = "us-east-1".into();
        config.credentials.key_id = "key".into();
        config.credentials.secret = "secret".into();
        config.set_endpoint("bucket.example.com".into());
        config.url_style = "path".into();
        change(&mut config);
        config.resolve(&url).unwrap()
    }

    fn settings() -> Parameters {
        let mut settings = Parameters::current("s3://bucket/key").unwrap();
        settings.user_agent.clear();
        settings
    }

    fn sign(
        auth: &Auth,
        operation: Operation,
        payload: &Payload,
        extra: &[(&str, &str)],
        seconds: u64,
    ) -> Result<Vec<Header>> {
        let mut parameters = settings();
        parameters.extra_headers = extra
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        let query = if operation == Operation::UploadPart {
            "partNumber=12&uploadId=opaque%26id"
        } else {
            ""
        };
        let object = ObjectUrl::parse("s3://bucket/key", auth)?;
        let signer = Signer {
            operation,
            auth,
            payload,
            host: &object.host,
            path: &object.path,
            query,
        };
        signer.headers(&parameters, None, seconds)
    }

    fn header<'a>(headers: &'a [Header], name: &str) -> Option<&'a str> {
        let found = headers.iter().find(|(known, _)| known.eq_ignore_ascii_case(name));
        found.map(|(_, value)| value.as_str())
    }

    fn authorization(headers: &[Header]) -> &str {
        header(headers, "Authorization").unwrap()
    }

    fn read(auth: &Auth, extra: &[(&str, &str)]) -> Result<Vec<Header>> {
        let payload = Payload::of(Operation::Read, &[]);
        sign(auth, Operation::Read, &payload, extra, NOON)
    }

    // The signatures are those that DuckDB's `s3_request_test.cpp` expects.

    #[test]
    fn requests_are_signed() {
        let auth = auth("s3", |config| {
            config.credentials.key_id = "AKIAIOSFODNN7EXAMPLE".into();
            config.credentials.secret = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into();
        });
        let payload = Payload::of(Operation::Read, &[]);
        let signer = Signer {
            operation: Operation::Read,
            auth: &auth,
            payload: &payload,
            host: "examplebucket.s3.amazonaws.com",
            path: "/test.txt",
            query: "",
        };
        let headers = signer.headers(&settings(), None, 1_369_353_600).unwrap();
        assert_eq!(
            header(&headers, "x-amz-content-sha256"),
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
        assert_eq!(
            authorization(&headers),
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=df548e2ce037944d03f3e68682813b093763996d597cf890ca3d9037fd231eb4"
        );
    }

    #[test]
    fn signatures_cover_the_query() {
        let auth = auth("s3", |_| {});
        let payload = Payload {
            content_type: "",
            ..Payload::of(Operation::UploadPart, &[])
        };
        let headers = sign(&auth, Operation::UploadPart, &payload, &[], 1_786_017_600).unwrap();
        assert_eq!(
            authorization(&headers),
            "AWS4-HMAC-SHA256 Credential=key/20260806/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=7d31006078e4c8754eb70f96358af8f4c84a60186bf8e8fe1605b9bb90fcffad"
        );
    }

    #[test]
    fn signatures_cover_optional_headers() {
        let auth = auth("s3", |config| {
            config.credentials.region = "eu-west-1".into();
            config.credentials.session_token = "token".into();
            config.options.kms_key_id = "kms-key".into();
            config.options.requester_pays = true;
        });
        let payload = Payload {
            md5: "content-md5".into(),
            ..Payload::of(Operation::Put, &[])
        };
        let headers = sign(&auth, Operation::Put, &payload, &[], 1_785_412_800).unwrap();
        assert_eq!(
            authorization(&headers),
            "AWS4-HMAC-SHA256 Credential=key/20260730/eu-west-1/s3/aws4_request, SignedHeaders=content-md5;content-type;host;x-amz-content-sha256;x-amz-date;x-amz-request-payer;x-amz-security-token;x-amz-server-side-encryption;x-amz-server-side-encryption-aws-kms-key-id, Signature=303dcf01c2ad19bf52fe539998ff6fa5d6a5d3ee54c6eb8cf6275ed5128e89b0"
        );
        for (operation, encrypted) in [
            (Operation::Check, false),
            (Operation::Read, false),
            (Operation::Delete, false),
            (Operation::BulkDelete, false),
            (Operation::UploadPart, false),
            (Operation::CompleteUpload, false),
            (Operation::AbortUpload, false),
            (Operation::InitiateUpload, true),
        ] {
            let headers = sign(&auth, operation, &payload, &[], NOON).unwrap();
            let key = header(&headers, "x-amz-server-side-encryption-aws-kms-key-id");
            assert_eq!(key, encrypted.then_some("kms-key"), "{operation:?}");
        }
    }

    #[test]
    fn configured_headers_are_signed_as_the_server_reads_them() {
        let auth = auth("s3", |_| {});
        let headers = read(
            &auth,
            &[
                ("X-AmZ-Meta-Color", "\t blue  green \t"),
                ("x-GoOg-Meta-Mode", "  fast\tmode  "),
                ("X-Ordinary", "value"),
            ],
        )
        .unwrap();
        assert_eq!(
            authorization(&headers),
            "AWS4-HMAC-SHA256 Credential=key/20260831/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-meta-color;x-goog-meta-mode, Signature=3ed4748c9e12b8756c2328d76892759de1d0bea864f52926473f594f2c38e89d"
        );
        assert_eq!(header(&headers, "x-amz-meta-color"), Some("\t blue  green \t"));
        let headers = read(
            &auth,
            &[("X-AmZ-Meta-Empty", ""), ("x-GoOg-Meta-Whitespace", "\t  \t")],
        )
        .unwrap();
        assert!(
            authorization(&headers)
                .ends_with("5455a5d0c5002b36bdd90eb1719e3620ce3df4cfb1bd7d73e295721f96a7d787")
        );
        let region = [("X-AmZ-Meta-Region", "region-value")];
        let headers = read(&auth, &region).unwrap();
        assert!(
            authorization(&headers)
                .ends_with("826c88e7c2fb7eaac361dd8c8c3d82d8cad1b0e873fa424c7077c8c32e564595")
        );
        let headers = read(&auth.with_region("eu-west-1").unwrap(), &region).unwrap();
        assert!(
            authorization(&headers)
                .ends_with("63d1e86e39a4cc2c815cbd349d1dbc7358240af72d2b82a0a27045a76ff704fb")
        );
    }

    #[test]
    fn configured_headers_cannot_replace_our_own() {
        let auth = auth("s3", |_| {});
        let message = |extra: &[(&str, &str)]| read(&auth, extra).unwrap_err().raw_message().into_owned();
        assert_eq!(
            message(&[("RANGE", "bytes=0-1")]),
            "Configured S3 header \"RANGE\" conflicts with HTTPFS-owned header \"Range\""
        );
        assert_eq!(
            message(&[("x-other", "1"), ("X-Other", "2")]),
            "Configured S3 headers \"X-Other\" and \"x-other\" differ only by case"
        );
        assert!(read(&auth, &[("x-goog-user-project", "p")]).is_ok());
    }

    #[test]
    fn requests_without_credentials_and_with_a_token_are_not_signed() {
        let anonymous = auth("s3", |config| {
            config.credentials.key_id.clear();
            config.credentials.secret.clear();
        });
        let headers = read(&anonymous, &[]).unwrap();
        assert_eq!(headers, [("Host".to_owned(), "bucket.example.com".to_owned())]);
        let bearer = auth("gs", |config| {
            config.credentials.bearer_token = "token".into();
            config.options.user_project = "project".into();
        });
        let headers = read(&bearer, &[]).unwrap();
        assert_eq!(authorization(&headers), "Bearer token");
        assert_eq!(header(&headers, "x-goog-user-project"), Some("project"));
        assert_eq!(header(&headers, "x-amz-date"), None);
    }

    #[test]
    fn customer_keys_go_with_the_objects_they_encrypt() {
        let auth = auth("s3", |config| {
            config.options.customer_key =
                CustomerKey::parse("MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTIzNDU2Nzg5MDE=").ok();
        });
        let payload = Payload::of(Operation::Read, &[]);
        let sent = |operation| {
            let headers = sign(&auth, operation, &payload, &[], NOON).unwrap();
            header(&headers, "x-amz-server-side-encryption-customer-algorithm").is_some()
        };
        assert!(sent(Operation::Read) && sent(Operation::Check) && sent(Operation::UploadPart));
        assert!(!sent(Operation::Delete) && !sent(Operation::BulkDelete) && !sent(Operation::AbortUpload));
    }

    #[test]
    fn errors_say_what_the_server_said_and_what_may_be_wrong() {
        let auth = auth("s3", |_| {});
        let text = |status: u16, body: &str| {
            let mut response = Response::default();
            response.status = status;
            response.body = body.into();
            let error = error_of(Operation::Read, &auth, "s3://bucket/key?x=1", &response);
            error.raw_message().into_owned()
        };
        let refused = text(
            403,
            "<Error><Code>InvalidAccessKeyId</Code><Message>No such key</Message><AWSAccessKeyId>key</AWSAccessKeyId></Error>",
        );
        assert!(
            refused.starts_with("HTTP GET error reading 's3://bucket/key?x=1' (HTTP 403"),
            "{refused}"
        );
        assert!(
            refused.contains("\n\nInvalidAccessKeyId: No such key\nInvalid Access Key: \"key\""),
            "{refused}"
        );
        assert!(
            refused.contains("* Credentials are provided, but they did not work."),
            "{refused}"
        );
        assert!(refused.ends_with(LEGACY_URL_HINT), "{refused}");
        assert!(text(400, "").contains("* Provided region is: \"us-east-1\""));
        assert!(!text(500, "").contains("Authentication Failure"));
    }
}
