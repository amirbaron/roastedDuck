//! A remote file that is open for reading (`HTTPFileHandle`): what is known about it, and how
//! its ranges are read.
use std::io::Read;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::UNIX_EPOCH;

use roastedduck_buffer::BufferManager;
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::external_file_cache::Freshness;
use roastedduck_function::registered_files::FileHandle;
use ureq::http::{HeaderMap, Method};

use crate::download::Downloaded;
use crate::metadata_cache::{Cache, Entry};
use crate::parameters::{Header, Parameters, set_header};
use crate::read_buffer::ReadBuffer;
use crate::request::{Receiver, Request, Response, Session, status_error};
use crate::retry::Budget;
use crate::throughput::NetworkThroughput;
use crate::{freshness, io_error, logging};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The version of an object in a bucket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Version {
    /// `versionId` of S3.
    S3(String),
    /// `generation` of Google Cloud Storage.
    Generation(String),
}

/// What must still hold when a file is read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Condition {
    ETag(String),
    Generation(String),
}

impl Condition {
    fn value(&self) -> &str {
        match self {
            Self::ETag(value) | Self::Generation(value) => value,
        }
    }
}

/// How the reads of a file make sure that they are about the version it was opened with.
#[derive(Clone, Debug, Default)]
pub(crate) struct ReadConfig {
    etag: String,
    pub validate_etag: bool,
    pub condition: Option<Condition>,
    /// The version to read, instead of the latest one.
    pub version: Option<Version>,
}

impl ReadConfig {
    fn new(parameters: &Parameters, etag: &str) -> Self {
        let trimmed = etag.trim();
        let condition =
            (parameters.check_etag && is_strong(trimmed)).then(|| Condition::ETag(trimmed.to_owned()));
        Self {
            etag: etag.to_owned(),
            validate_etag: parameters.check_etag,
            condition,
            version: None,
        }
    }

    /// The generation a response has to be about.
    fn generation(&self) -> Option<&str> {
        match (&self.version, &self.condition) {
            (Some(Version::Generation(generation)), _) | (None, Some(Condition::Generation(generation))) => {
                Some(generation)
            }
            _ => None,
        }
    }

    fn accepts_etag(&self, etag: &str) -> bool {
        !self.validate_etag
            || self.etag.is_empty()
            || etag.is_empty()
            || unquoted(etag) == unquoted(&self.etag)
    }
}

fn unquoted(etag: &str) -> &str {
    let inner = etag.strip_prefix('"').and_then(|etag| etag.strip_suffix('"'));
    inner.unwrap_or(etag)
}

/// Whether an `ETag` promises the same bytes, as a condition on a range requires.
fn is_strong(etag: &str) -> bool {
    let inner = etag.strip_prefix('"').and_then(|etag| etag.strip_suffix('"'));
    inner.is_some_and(|etag| etag.bytes().all(|byte| !matches!(byte, 0..=0x20 | b'"' | 0x7f)))
}

/// A `HEAD`, or a `GET` of all or part of a file.
#[derive(Debug)]
pub(crate) struct ObjectRequest<'a> {
    pub method: Method,
    /// The offset and the length of the part.
    pub range: Option<(u64, u64)>,
    pub config: Option<&'a ReadConfig>,
}

/// Sends the requests for one file.
pub(crate) trait Service: std::fmt::Debug + Send + Sync {
    fn session(&self) -> &Session;
    fn parameters(&self) -> Arc<Parameters>;
    fn request(&self, request: &ObjectRequest<'_>, receiver: Option<&mut Receiver<'_>>) -> Result<Response>;
    /// The error for a response with a status of failure.
    fn status_error(&self, method: &Method, response: &Response) -> Error;

    fn version_of(&self, _: &HeaderMap) -> Result<Option<Version>> {
        Ok(None)
    }

    /// Adds to `config` what `version` of the file asks for.
    fn adjust(&self, _config: &mut ReadConfig, _version: Option<&Version>) {}

    fn version_tag(&self, _: Option<&Version>, etag: &str) -> String {
        etag.to_owned()
    }

    /// The region the server sent us to.
    fn redirected_region(&self) -> Option<String> {
        None
    }

    fn use_region(&self, _: &str) -> Result<()> {
        Ok(())
    }

    /// Whether a file whose server does not support ranges is downloaded.
    fn falls_back(&self) -> bool {
        true
    }
}

/// A file behind an HTTP URL.
#[derive(Debug)]
pub(crate) struct Plain {
    session: Session,
    parameters: Arc<Parameters>,
    url: String,
    /// The name of the file, which is not its URL for `hf://`.
    path: String,
}

impl Plain {
    pub(crate) fn new(path: &str, url: String, parameters: Parameters) -> Self {
        Self {
            session: Session::current(),
            parameters: Arc::new(parameters),
            url,
            path: path.to_owned(),
        }
    }
}

impl Service for Plain {
    fn session(&self) -> &Session {
        &self.session
    }

    fn parameters(&self) -> Arc<Parameters> {
        Arc::clone(&self.parameters)
    }

    fn request(&self, request: &ObjectRequest<'_>, receiver: Option<&mut Receiver<'_>>) -> Result<Response> {
        let mut headers: Vec<Header> = Vec::new();
        self.parameters.configure(&mut headers);
        // What a read is about is not for configured headers to change.
        match request.range {
            Some((offset, length)) => {
                set_header(
                    &mut headers,
                    "Range",
                    format!("bytes={offset}-{}", offset + length - 1),
                );
            }
            None => headers.retain(|(name, _)| !name.eq_ignore_ascii_case("range")),
        }
        if let Some(Condition::ETag(etag)) = request.config.and_then(|config| config.condition.as_ref()) {
            set_header(&mut headers, "If-Match", etag.as_str());
        }
        let sent = Request {
            method: request.method.clone(),
            url: &self.url,
            access: Some(&self.path),
            headers,
            body: &[],
        };
        let mut budget = Budget::new(self.parameters.retry);
        self.session
            .send(&self.parameters, &sent, &mut budget, receiver)?
            .or_error()
    }

    fn status_error(&self, method: &Method, response: &Response) -> Error {
        let details = if response.status == 416 {
            " This could mean the file was changed. Try disabling the duckdb http metadata cache if enabled, and confirm the server supports range requests."
        } else {
            ""
        };
        let url = if *method == Method::HEAD {
            &self.path
        } else {
            &self.url
        };
        status_error(response, method, "on", url, details)
    }
}

/// What the handles of a query share about one path (`HTTPFileState`).
#[derive(Debug, Default)]
struct FileState {
    shared: Mutex<Shared>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct Shared {
    file: Option<Arc<CachedFile>>,
    downloading: bool,
    /// Whether the server supports ranges, once that is known.
    ranges: Option<bool>,
    probing: bool,
}

/// A file that was downloaded, and what the server said about it.
#[derive(Debug)]
struct CachedFile {
    data: Downloaded,
    entry: Entry,
}

impl FileState {
    fn of(path: &str) -> Arc<Self> {
        roastedduck_function::file_system::opener()
            .map(|client| {
                client
                    .query_cache()
                    .get_or_insert_with(format!("httpfs.file:{path}"), Self::default)
            })
            .unwrap_or_default()
    }

    fn file(&self) -> Option<Arc<CachedFile>> {
        lock(&self.shared).file.clone()
    }

    /// Forgets the download and what is known about the server.
    fn reset(&self) {
        let mut shared = lock(&self.shared);
        shared.file = None;
        shared.ranges = None;
    }

    /// The download, or the right to make it once no other handle does.
    fn begin_download(&self) -> std::result::Result<Arc<CachedFile>, Turn<'_>> {
        let mut shared = lock(&self.shared);
        while shared.downloading {
            shared = self.changed.wait(shared).unwrap_or_else(PoisonError::into_inner);
        }
        if let Some(file) = &shared.file {
            return Ok(Arc::clone(file));
        }
        shared.downloading = true;
        Err(Turn {
            state: self,
            end: |shared| shared.downloading = false,
        })
    }

    /// Whether ranges are supported; if nobody knows, the right to find out.
    fn begin_range(&self) -> (Option<bool>, Option<Turn<'_>>) {
        let mut shared = lock(&self.shared);
        while shared.probing && shared.ranges.is_none() {
            shared = self.changed.wait(shared).unwrap_or_else(PoisonError::into_inner);
        }
        if shared.ranges.is_some() {
            return (shared.ranges, None);
        }
        shared.probing = true;
        (
            None,
            Some(Turn {
                state: self,
                end: |shared| shared.probing = false,
            }),
        )
    }

    fn set_ranges(&self, supported: bool) {
        let mut shared = lock(&self.shared);
        if shared.ranges != Some(supported) {
            shared.ranges = Some(supported);
            self.changed.notify_all();
        }
    }
}

/// A job that one handle does while the others wait for its end.
struct Turn<'a> {
    state: &'a FileState,
    end: fn(&mut Shared),
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        (self.end)(&mut lock(&self.state.shared));
        self.state.changed.notify_all();
    }
}

#[derive(Debug)]
pub(crate) struct RemoteFile {
    path: String,
    service: Arc<dyn Service>,
    state: Arc<FileState>,
    manager: Option<BufferManager>,
    config: ReadConfig,
    entry: Entry,
    /// The strictest limit of all responses so far.
    freshness: Mutex<Option<Freshness>>,
    throughput: Mutex<NetworkThroughput>,
    /// The read buffer of a handle opened without direct I/O; `None` reads exact ranges.
    buffer: Option<Mutex<ReadBuffer>>,
}

/// Whether the rest of the opening needs anything else than what is known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Known {
    Everything,
    /// The file has to be downloaded.
    Nothing,
}

const RANGE_NOT_SUPPORTED: &str = "Content-Length from server mismatches requested range, server may not support range requests. You can try to resolve this by enabling `SET force_download=true`";

impl RemoteFile {
    pub(crate) fn open(path: &str, service: Arc<dyn Service>) -> Result<Self> {
        let manager = roastedduck_function::file_system::opener()
            .and_then(|client| client.external_file_cache())
            .map(|cache| cache.buffer_manager().clone());
        let mut file = Self {
            path: path.to_owned(),
            service,
            state: FileState::of(path),
            manager,
            config: ReadConfig::default(),
            entry: Entry::default(),
            freshness: Mutex::default(),
            throughput: Mutex::default(),
            buffer: None,
        };
        file.initialize()?;
        Ok(file)
    }

    /// A handle for reads that are not aligned to anything: they share a read buffer.
    pub(crate) fn buffered(mut self) -> Self {
        self.buffer = Some(Mutex::default());
        self
    }

    fn initialize(&mut self) -> Result<()> {
        let parameters = self.service.parameters();
        if parameters.force_download {
            self.config = self.read_config(&parameters);
            let file = self.download()?;
            self.adopt(&parameters, file.entry.clone())?;
            return Ok(());
        }
        let cache = Cache::current();
        if let Some(entry) = cache.as_ref().and_then(|cache| cache.find(&self.path)) {
            self.adopt(&parameters, entry)?;
            self.config = self.read_config(&parameters);
            return Ok(());
        }
        let known = self.load(&parameters)?;
        self.config = self.read_config(&parameters);
        let size = self.entry.size;
        if known == Known::Nothing || size < parameters.download_threshold.max(1) {
            // Nothing was read under the ETag of the HEAD: servers may answer HEAD and GET with
            // different ones, and the download is what this handle reads.
            self.config.etag.clear();
            if matches!(self.config.condition, Some(Condition::ETag(_))) {
                self.config.condition = None;
            }
            let file = self.download()?;
            if known == Known::Nothing {
                self.adopt(&parameters, file.entry.clone())?;
            }
            self.entry.size = file.data.size;
        }
        if let Some(cache) = cache {
            let mut entry = self.entry.clone();
            entry.freshness = *lock(&self.freshness);
            entry.region = self.service.redirected_region();
            cache.insert(&self.path, entry);
        }
        Ok(())
    }

    /// Takes over what is known about the file.
    fn adopt(&mut self, parameters: &Parameters, entry: Entry) -> Result<()> {
        *lock(&self.freshness) = entry.freshness.filter(|_| !parameters.ignores_cache_policy);
        if let Some(region) = &entry.region {
            self.service.use_region(region)?;
        }
        self.entry = entry;
        Ok(())
    }

    /// Finds the size and the version of the file (`LoadFileInfo`).
    fn load(&mut self, parameters: &Parameters) -> Result<Known> {
        if let Some(file) = self.state.file() {
            self.adopt(parameters, file.entry.clone())?;
            return Ok(Known::Everything);
        }
        if let Some(entry) = Cache::listing().and_then(|listing| listing.find(&self.path)) {
            self.adopt(parameters, entry)?;
            return Ok(Known::Everything);
        }
        let head = |file: &Self| {
            let request = ObjectRequest {
                method: Method::HEAD,
                range: None,
                config: None,
            };
            file.service.request(&request, None)
        };
        let mut response = head(self)?;
        if response.status != 200 {
            if matches!(response.status, 301 | 404) {
                return Err(self.service.status_error(&Method::HEAD, &response));
            }
            // A signature can be for GET only. Two bytes tell the size as well.
            let Some(probe) = self.probe(parameters)? else {
                return Ok(Known::Nothing);
            };
            response = probe;
            if response.status == 206 && size_in_range(&response).is_none() {
                // The probe may have found the right region, where HEAD works.
                response = head(self)?;
                if response.status != 200 {
                    return Err(io_error(format!(
                        "Unable to determine the size of \"{}\": the HEAD request failed with {}, and the ranged GET used instead did not expose Content-Range (a browser hides it unless the server's CORS rules expose it)",
                        self.path, response.status
                    )));
                }
            } else if !matches!(response.status, 200 | 202 | 206) {
                return Err(self.service.status_error(&Method::GET, &response));
            }
        }
        self.note_freshness(parameters, &response);
        self.entry = entry_of(&*self.service, &response)?;
        let ranges = response.header("accept-ranges").map(str::trim);
        if ranges.is_some_and(|ranges| ranges.eq_ignore_ascii_case("bytes")) {
            self.state.set_ranges(true);
        }
        Ok(Known::Everything)
    }

    /// The response to a `GET` of two bytes; `None` when the server does not support ranges and
    /// the file is to be downloaded.
    fn probe(&self, parameters: &Parameters) -> Result<Option<Response>> {
        let config = self.read_config(parameters);
        match self.request_range(&config, 0, RangeTarget::Discard(2))? {
            RangeAnswer::Response(response) => Ok(Some(response)),
            RangeAnswer::Unsupported if self.falls_back(parameters) => Ok(None),
            RangeAnswer::Unsupported => Err(range_not_supported()),
        }
    }

    fn falls_back(&self, parameters: &Parameters) -> bool {
        parameters.fallback && self.service.falls_back()
    }

    fn read_config(&self, parameters: &Parameters) -> ReadConfig {
        let mut config = ReadConfig::new(parameters, &self.entry.etag);
        self.service.adjust(&mut config, self.entry.version.as_ref());
        config
    }

    fn note_freshness(&self, parameters: &Parameters, response: &Response) {
        if parameters.ignores_cache_policy {
            return;
        }
        if let Some(exchange) = response.exchange {
            let limit = freshness::of_response(&response.headers, exchange, &parameters.extra_headers);
            let mut freshness = lock(&self.freshness);
            *freshness = Freshness::stricter(*freshness, limit);
        }
    }

    /// The whole file, from this query's download if there is one.
    fn download(&self) -> Result<Arc<CachedFile>> {
        let turn = match self.state.begin_download() {
            Ok(file) => {
                self.verify_cached(&file)?;
                return Ok(file);
            }
            Err(turn) => turn,
        };
        let parameters = self.service.parameters();
        let manager = self
            .manager
            .clone()
            .ok_or_else(|| io_error("Full HTTP download requires a database buffer manager"))?;
        let mut data = None;
        let mut receive = |response: &Response, body: &mut dyn Read| {
            if self.is_condition_failure(&self.config, response) {
                return Ok(());
            }
            if response.status >= 400 {
                return Err(self.service.status_error(&Method::GET, response));
            }
            if response.status < 300 {
                self.verify_version(&self.config, response)?;
                self.note_freshness(&parameters, response);
                data = Some(Downloaded::read(body, manager.clone())?);
            }
            Ok(())
        };
        let request = ObjectRequest {
            method: Method::GET,
            range: None,
            config: Some(&self.config),
        };
        let response = self.service.request(&request, Some(&mut receive))?;
        self.verify_condition(&self.config, &response)?;
        let Some(data) = data.filter(|_| response.status == 200) else {
            return Err(self.service.status_error(&Method::GET, &response));
        };
        let mut entry = entry_of(&*self.service, &response)?;
        entry.size = data.size;
        entry.freshness = *lock(&self.freshness);
        entry.region = self.service.redirected_region();
        // A request for a version is about it even if the response does not repeat it.
        entry.version = entry.version.or_else(|| self.config.version.clone()).or_else(|| {
            self.config
                .generation()
                .map(|generation| Version::Generation(generation.into()))
        });
        if entry.etag.is_empty()
            && let Some(Condition::ETag(etag)) = &self.config.condition
        {
            entry.etag.clone_from(etag);
        }
        let file = Arc::new(CachedFile { data, entry });
        lock(&self.state.shared).file = Some(Arc::clone(&file));
        drop(turn);
        Ok(file)
    }

    /// Whether the server refused a request because the file changed.
    fn is_condition_failure(&self, config: &ReadConfig, response: &Response) -> bool {
        response.status == 412 && config.condition.is_some()
    }

    fn verify_condition(&self, config: &ReadConfig, response: &Response) -> Result<()> {
        let Some(condition) = config.condition.as_ref().filter(|_| response.status == 412) else {
            return Ok(());
        };
        Cache::erase_shared(&self.path);
        let kind = match condition {
            Condition::ETag(_) => "ETag",
            Condition::Generation(_) => "Object version",
        };
        Err(response.attach_to(Error::new(
            ErrorKind::Http,
            format!(
                "{kind} on reading file \"{}\" changed after it was opened: the server rejected {}",
                self.path,
                condition.value()
            ),
        )))
    }

    /// Compares the version of a response with the one the file was opened with.
    fn verify_version(&self, config: &ReadConfig, response: &Response) -> Result<()> {
        if let Some(expected) = config.generation()
            && let Some(Version::Generation(actual)) = self.service.version_of(&response.headers)?
            && actual != expected
        {
            Cache::erase_shared(&self.path);
            return Err(response.attach_to(Error::new(
                ErrorKind::Http,
                format!(
                    "GCS generation on reading file \"{}\" was initially {expected} and now it returned {actual}",
                    self.path
                ),
            )));
        }
        let etag = response.header("etag").unwrap_or_default();
        if config.accepts_etag(etag) {
            return Ok(());
        }
        Cache::erase_shared(&self.path);
        Err(response.attach_to(Error::new(
            ErrorKind::Http,
            format!(
                "ETag on reading file \"{}\" was initially {} and now it returned {etag}, this likely means the remote file has changed.\nFor parquet or similar single table sources, consider retrying the query, for persistent FileHandles such as databases consider `DETACH` and re-`ATTACH` \nYou can disable checking etags via `SET unsafe_disable_etag_checks = true;`",
                self.path, config.etag
            ),
        )))
    }

    /// Makes sure that the download of the query is what this handle was opened for.
    fn verify_cached(&self, file: &CachedFile) -> Result<()> {
        let actual = match &file.entry.version {
            Some(Version::Generation(generation)) => Some(generation.as_str()),
            _ => None,
        };
        let expected = self.config.generation();
        // A version that was asked for needs no confirmation, a condition does.
        let unconfirmed = self.config.version.is_some() && file.entry.version.is_none();
        let same_version = expected.is_none() || actual == expected || unconfirmed;
        if same_version && self.config.accepts_etag(&file.entry.etag) {
            return Ok(());
        }
        Cache::erase_shared(&self.path);
        Err(Error::new(
            ErrorKind::Http,
            format!(
                "Cached contents of file \"{}\" do not match the version captured when it was opened",
                self.path
            ),
        ))
    }

    /// One range request. An answer of the server that is no success is an error, except for
    /// the statuses that only an opening of the file has to judge.
    fn request_range(
        &self,
        config: &ReadConfig,
        offset: u64,
        target: RangeTarget<'_>,
    ) -> Result<RangeAnswer> {
        let parameters = self.service.parameters();
        let coordinates = self.falls_back(&parameters);
        let (known, turn) = if coordinates {
            self.state.begin_range()
        } else {
            (None, None)
        };
        if known == Some(false) {
            return Ok(RangeAnswer::Unsupported);
        }
        let (mut buffer, length) = match target {
            RangeTarget::Discard(length) => (None, length),
            RangeTarget::Fill(buffer) => {
                let length = buffer.len() as u64;
                (Some(buffer), length)
            }
        };
        let mut unsupported = false;
        let mut filled = 0;
        let mut receive = |response: &Response, body: &mut dyn Read| {
            if self.is_condition_failure(config, response) {
                return Ok(());
            }
            if response.status >= 400 {
                return Err(self.service.status_error(&Method::GET, response));
            }
            if response.status >= 300 {
                return Ok(());
            }
            self.verify_version(config, response)?;
            self.note_freshness(&parameters, response);
            if response
                .number("content-length")
                .is_some_and(|sent| sent != length)
            {
                // The body is most likely the whole file: leave it.
                unsupported = true;
                return Ok(());
            }
            if coordinates && response.status == 206 {
                self.state.set_ranges(true);
            }
            filled = 0;
            let excess = match &mut buffer {
                Some(buffer) => {
                    while filled < buffer.len() {
                        let count = body.read(&mut buffer[filled..]).map_err(io_error)?;
                        if count == 0 {
                            break;
                        }
                        filled += count;
                    }
                    // Reading on to the end also lets the connection be used again.
                    body.read(&mut [0]).map_err(io_error)? != 0
                }
                None => {
                    std::io::copy(body, &mut std::io::sink()).map_err(io_error)?;
                    false
                }
            };
            if excess {
                return Err(Error::new(
                    ErrorKind::Http,
                    "Server sent back more data than expected, `SET force_download=true` might help in this case",
                ));
            }
            Ok(())
        };
        let request = ObjectRequest {
            method: Method::GET,
            range: Some((offset, length)),
            config: Some(config),
        };
        let response = self.service.request(&request, Some(&mut receive))?;
        if unsupported {
            if coordinates {
                self.state.set_ranges(false);
            }
            return Ok(RangeAnswer::Unsupported);
        }
        if response.succeeded() && buffer.is_some() && filled as u64 != length {
            return Err(io_error(format!(
                "Short read for HTTP GET to '{}': requested range bytes={offset}-{} ({length} bytes), but received {filled} bytes",
                self.path,
                offset + length - 1
            )));
        }
        if response.succeeded() {
            if coordinates {
                self.state.set_ranges(true);
            }
            let bytes = if response.received == 0 {
                length
            } else {
                response.received
            };
            lock(&self.throughput).record(bytes, response.first_byte, response.total);
        }
        drop(turn);
        Ok(RangeAnswer::Response(response))
    }

    /// Fills `out` from `offset`; `false` when the server does not support ranges and the file
    /// was downloaded instead.
    fn read_range(&self, offset: u64, out: &mut [u8]) -> Result<bool> {
        let response = match self.request_range(&self.config, offset, RangeTarget::Fill(out))? {
            RangeAnswer::Response(response) => response,
            RangeAnswer::Unsupported if self.falls_back(&self.service.parameters()) => {
                self.fall_back()?;
                return Ok(false);
            }
            RangeAnswer::Unsupported => return Err(range_not_supported()),
        };
        self.verify_condition(&self.config, &response)?;
        if matches!(response.status, 200..=299) {
            Ok(true)
        } else {
            Err(self.service.status_error(&Method::GET, &response))
        }
    }

    fn fall_back(&self) -> Result<()> {
        if let Some(logger) = &self.service.session().logger {
            logger.warning(&format!(
                "Falling back to full file download for file '{}': the server does not support HTTP range requests. Performance and memory usage are potentially degraded.",
                self.path
            ))?;
        }
        let downloaded = self.download()?.data.size;
        if downloaded == self.entry.size {
            return Ok(());
        }
        self.state.reset();
        Err(Error::new(
            ErrorKind::Http,
            format!(
                "The size reported by HEAD for '{}' was {} bytes, but the full GET downloaded {downloaded} bytes. You can try to resolve this by enabling `SET force_download=true`",
                self.path, self.entry.size
            ),
        ))
    }

    fn read_cached(&self, file: &CachedFile, offset: u64, buffer: &mut [u8]) -> Result<usize> {
        self.verify_cached(file)?;
        if file.data.size < offset + buffer.len() as u64 {
            return Err(io_error(
                "Cached file length can't satisfy the requested Read. You can try to resolve this by enabling `SET force_download=true`",
            ));
        }
        file.data.read_at(offset, buffer)
    }
}

enum RangeTarget<'a> {
    Fill(&'a mut [u8]),
    /// Read this many bytes and drop them.
    Discard(u64),
}

enum RangeAnswer {
    Response(Response),
    /// The server sent something else than the range.
    Unsupported,
}

fn range_not_supported() -> Error {
    Error::new(ErrorKind::Http, RANGE_NOT_SUPPORTED)
}

/// The number at the start of a header, as `std::stoull` reads it.
fn leading_number(text: &str) -> Option<u64> {
    let text = text.trim_start();
    let end = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    text[..end].parse().ok()
}

/// The size of the whole file in the response to a request for a range.
fn size_in_range(response: &Response) -> Option<u64> {
    leading_number(response.header("content-range")?.split_once('/')?.1)
}

/// What a response says about its file (`ReadFileInfo`).
fn entry_of(service: &dyn Service, response: &Response) -> Result<Entry> {
    let length = || leading_number(response.header("content-length")?);
    let modified = response
        .header("last-modified")
        .and_then(|date| httpdate::parse_http_date(date).ok())
        .and_then(|date| date.duration_since(UNIX_EPOCH).ok())
        .and_then(|age| i64::try_from(age.as_micros()).ok());
    Ok(Entry {
        size: size_in_range(response).or_else(length).unwrap_or(0),
        modified: modified.unwrap_or(0),
        etag: response.header("etag").unwrap_or_default().to_owned(),
        version: service.version_of(&response.headers)?,
        ..Entry::default()
    })
}

impl FileHandle for RemoteFile {
    fn network_throughput(&self) -> Option<(f64, f64)> {
        lock(&self.throughput).estimate()
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize> {
        let left = usize::try_from(self.entry.size.saturating_sub(offset)).unwrap_or(usize::MAX);
        let count = buffer.len().min(left);
        let buffer = &mut buffer[..count];
        if buffer.is_empty() {
            return Ok(0);
        }
        if let Some(file) = self.state.file() {
            return self.read_cached(&file, offset, buffer);
        }
        let complete = match &self.buffer {
            Some(state) => lock(state).read(self.entry.size, offset, buffer, |position, bytes| {
                self.read_range(position, bytes)
            })?,
            None => self.read_range(offset, buffer)?,
        };
        if complete {
            return Ok(count);
        }
        match self.state.file() {
            Some(file) => self.read_cached(&file, offset, buffer),
            None => Err(Error::new(
                ErrorKind::Http,
                "Failed to read from HTTP file after automatically retrying a full file download.",
            )),
        }
    }

    fn write_at(&self, _: u64, _: &[u8]) -> Result<usize> {
        Err(Error::not_implemented("Writing to HTTP files not implemented"))
    }

    fn size(&self) -> Result<u64> {
        Ok(self.entry.size)
    }

    fn modified(&self) -> Result<i64> {
        Ok(self.entry.modified)
    }

    fn version_tag(&self) -> Result<String> {
        Ok(self
            .service
            .version_tag(self.entry.version.as_ref(), &self.entry.etag))
    }

    fn freshness(&self) -> Option<Freshness> {
        *lock(&self.freshness)
    }

    fn flush(&self) -> Result<()> {
        Ok(())
    }
}

/// Opens `path` for `system`, which names it in the log.
pub(crate) fn open(
    system: &'static str,
    path: &str,
    service: Arc<dyn Service>,
    buffered: bool,
) -> Result<Arc<dyn FileHandle>> {
    let file = RemoteFile::open(path, service)?;
    let file = if buffered { file.buffered() } else { file };
    Ok(logging::logged_file(Arc::new(file), system, path.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_strong_etags_become_conditions() {
        for (etag, strong) in [
            ("\"abc\"", true),
            ("\"\"", true),
            ("W/\"abc\"", false),
            ("abc", false),
            ("\"a b\"", false),
            ("\"a\"b\"", false),
            ("\"", false),
        ] {
            assert_eq!(is_strong(etag), strong, "{etag}");
        }
    }

    #[test]
    fn etags_are_compared_without_their_quotes() {
        let config = ReadConfig {
            etag: "\"abc\"".into(),
            validate_etag: true,
            ..ReadConfig::default()
        };
        assert!(config.accepts_etag("abc"));
        assert!(config.accepts_etag(""));
        assert!(!config.accepts_etag("\"abd\""));
    }

    #[test]
    fn sizes_are_read_as_far_as_they_are_numbers() {
        assert_eq!(leading_number(" 12"), Some(12));
        assert_eq!(leading_number("12, 13"), Some(12));
        assert_eq!(leading_number("*"), None);
        assert_eq!(leading_number(""), None);
    }

    #[test]
    fn one_handle_probes_and_the_others_wait() {
        let state = FileState::default();
        let (known, turn) = state.begin_range();
        assert!(known.is_none() && turn.is_some());
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                let (known, turn) = state.begin_range();
                (known, turn.is_some())
            });
            state.set_ranges(false);
            assert_eq!(waiting.join().unwrap(), (Some(false), false));
        });
        drop(turn);
        state.reset();
        // A probe that found nothing out leaves its turn to the next.
        assert!(state.begin_range().1.is_some());
        assert!(state.begin_range().1.is_some());
    }
}
