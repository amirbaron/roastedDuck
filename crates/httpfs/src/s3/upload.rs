//! Writing a file to S3 (`S3UploadSession`): one request for a small file, and otherwise parts
//! that are uploaded while the next ones are written.
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use roastedduck_buffer::{BufferHandle, BufferManager, MemoryTag};
use roastedduck_common::threads::HELPER_THREADS;
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::FunctionClient;
use roastedduck_function::file_system::activate_opener;
use roastedduck_function::registered_files::FileHandle;

use super::auth::{Auth, Reading};
use super::provider::Provider;
use super::request::{Answer, Call, Operation, Requester};
use super::settings::PartSizes;
use super::url::{self, ObjectUrl};
use super::{setting, xml};
use crate::io_error;
use crate::metadata_cache::Cache;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Memory for a part, which counts towards `memory_limit`.
struct Part {
    pin: BufferHandle,
    capacity: usize,
    length: usize,
}

impl Part {
    fn new(manager: &BufferManager, capacity: usize) -> Result<Self> {
        Ok(Self {
            pin: manager.allocate(MemoryTag::Extension, capacity, true)?,
            capacity,
            length: 0,
        })
    }

    fn is_full(&self) -> bool {
        self.length == self.capacity
    }

    /// Takes as much of `bytes` as there is room for.
    fn append(&mut self, bytes: &[u8]) -> usize {
        let count = bytes.len().min(self.capacity - self.length);
        // SAFETY: the buffer has `capacity` bytes, nothing else refers to it while `self` is
        // borrowed mutably, and `count` bytes fit behind the first `length`.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.pin.as_ptr().add(self.length), count);
        }
        self.length += count;
        count
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: `append` initialized the first `length` bytes, and the pin keeps them loaded.
        unsafe { std::slice::from_raw_parts(self.pin.as_ptr(), self.length) }
    }
}

/// Why an upload failed.
struct Failure {
    error: Error,
    /// Whether the server may have carried out the request. The upload is then left alone.
    ambiguous: bool,
}

impl Failure {
    /// The error to report, which also tells that the upload could not be aborted.
    fn with(self, abort_error: Option<Error>) -> Error {
        match abort_error {
            Some(also) => self
                .error
                .with_message_suffix(&format!("\n\nAdditionally, {}", also.raw_message())),
            None => self.error,
        }
    }
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self {
            error,
            ambiguous: false,
        }
    }
}

type Outcome<T> = std::result::Result<T, Failure>;

fn ambiguous<T>(message: String) -> Outcome<T> {
    Err(Failure {
        error: io_error(message),
        ambiguous: true,
    })
}

/// The requests of an upload.
#[derive(Debug)]
struct Requests {
    requester: Requester,
    path: String,
}

impl Requests {
    fn run(&self, operation: Operation, query: Vec<(&str, String)>, body: &[u8]) -> Result<Answer> {
        let mut call = Call::new(operation, &self.path);
        call.query = query;
        call.body = body;
        self.requester.run(&call, None)
    }

    /// Starts an upload in parts and returns its name.
    fn initialize(&self) -> Outcome<String> {
        let answer = self.run(Operation::InitiateUpload, vec![("uploads", String::new())], &[])?;
        let unknown = |what: &str| {
            ambiguous(format!(
                "S3 multipart upload initialization for \"{}\" {what}; the request was not retried and cannot be aborted without an upload ID",
                answer.display_url
            ))
        };
        if answer.response.connection_failure().is_some() {
            return unknown("has an unknown outcome because the response was not received");
        }
        if !matches!(answer.response.status, 200..=299) {
            return Err(answer.error().into());
        }
        match xml::parse_reply(&answer.response.body) {
            Some(xml::Reply::Initialized { upload_id }) => Ok(upload_id),
            Some(_) => unknown("returned an unrecognized response"),
            None => unknown("returned malformed XML"),
        }
    }

    fn put(&self, operation: Operation, query: Vec<(&str, String)>, body: &[u8]) -> Result<Answer> {
        let answer = self.run(operation, query, body)?;
        if let Some(reason) = answer.response.connection_failure() {
            return Err(io_error(format!(
                "S3 upload request for \"{}\" could not be completed: {reason}",
                answer.display_url
            )));
        }
        let accepted =
            answer.response.status == 200 || operation == Operation::Put && answer.response.status == 201;
        if accepted { Ok(answer) } else { Err(answer.error()) }
    }

    /// Uploads a part, counted from one, and returns its `ETag`.
    fn put_part(&self, upload_id: &str, number: usize, body: &[u8]) -> Result<String> {
        let query = vec![
            ("partNumber", number.to_string()),
            ("uploadId", upload_id.to_owned()),
        ];
        let answer = self.put(Operation::UploadPart, query, body)?;
        match answer.response.header("etag") {
            Some(etag) if !etag.is_empty() => Ok(etag.to_owned()),
            _ => Err(io_error("Unexpected response when uploading to S3")),
        }
    }

    fn complete(&self, upload_id: &str, etags: &[String]) -> Outcome<()> {
        let body = xml::completion_request(etags.iter().map(String::as_str));
        let query = vec![("uploadId", upload_id.to_owned())];
        let answer = self.run(Operation::CompleteUpload, query, body.as_bytes())?;
        let url = &answer.display_url;
        let unknown = |what: &str| ambiguous(format!("S3 multipart upload completion for \"{url}\" {what}"));
        if answer.response.connection_failure().is_some() {
            return unknown(
                "has an unknown outcome because the response was not received; the request was not retried or aborted",
            );
        }
        if !matches!(answer.response.status, 200..=299) {
            return Err(answer.error().into());
        }
        match xml::parse_reply(&answer.response.body) {
            Some(xml::Reply::Completed) => Ok(()),
            Some(xml::Reply::Failed(failure)) => {
                let code = if failure.code.is_empty() {
                    "S3 returned an embedded error"
                } else {
                    &failure.code
                };
                let separator = if failure.message.is_empty() { "" } else { ": " };
                let message = format!(
                    "S3 multipart upload completion for \"{url}\" failed: {code}{separator}{}",
                    failure.message
                );
                let error = Error::new(ErrorKind::Http, message);
                Err(answer.response.attach_to(error).into())
            }
            Some(_) => unknown("returned an unrecognized response; the request was not retried or aborted"),
            None => unknown("returned malformed XML; the request was not retried or aborted"),
        }
    }

    /// Makes the server forget the parts.
    fn abort(&self, upload_id: &str) -> Result<()> {
        let query = vec![("uploadId", upload_id.to_owned())];
        let answer = self
            .run(Operation::AbortUpload, query, &[])
            .and_then(Answer::or_error)
            .map_err(|error| {
                let auth = &self.requester.snapshot().auth;
                Error::new(
                    error.kind(),
                    format!(
                        "Failed to abort S3 multipart upload for \"{}\": the cleanup request could not be completed",
                        url::display(&self.path, auth)
                    ),
                )
            })?;
        if answer.response.status == 204 {
            Ok(())
        } else {
            Err(answer
                .error()
                .with_message_prefix("Failed to abort S3 multipart upload: "))
        }
    }
}

#[derive(Default)]
struct Progress {
    /// How many parts are being uploaded, and how many were.
    active: usize,
    done: u64,
    /// Those of the parts that were uploaded.
    etags: Vec<Option<String>>,
    failure: Option<Failure>,
}

/// The parts of an upload, each on its way in a thread of its own.
#[derive(Default)]
struct Parts {
    progress: Mutex<Progress>,
    changed: Condvar,
}

impl Parts {
    fn wait_while(&self, mut waits: impl FnMut(&Progress) -> bool) -> MutexGuard<'_, Progress> {
        self.changed
            .wait_while(lock(&self.progress), |progress| waits(progress))
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn finish(&self, index: usize, result: Result<String>) {
        let mut progress = lock(&self.progress);
        match result {
            Ok(etag) => progress.etags[index] = Some(etag),
            Err(error) => {
                progress.failure.get_or_insert(error.into());
            }
        }
        progress.active -= 1;
        progress.done += 1;
        drop(progress);
        self.changed.notify_all();
    }

    fn check(progress: &Progress) -> Result<()> {
        let failure = progress.failure.as_ref();
        failure.map_or(Ok(()), |failure| Err(failure.error.clone()))
    }
}

/// Where an upload stands.
enum Phase {
    Writing,
    Finished,
    Failed(Error),
    Aborted,
}

struct State {
    phase: Phase,
    length: u64,
    part: Option<Part>,
    upload_id: Option<Arc<str>>,
}

/// A file that is open for writing.
pub(super) struct Upload {
    requests: Arc<Requests>,
    parts: Arc<Parts>,
    manager: BufferManager,
    opener: Option<Arc<FunctionClient>>,
    sizes: PartSizes,
    /// How many parts may be on their way at a time.
    most_active: usize,
    state: Mutex<State>,
}

impl std::fmt::Debug for Upload {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Upload")
            .field("path", &self.requests.path)
            .finish_non_exhaustive()
    }
}

impl Upload {
    pub(super) fn open(path: &str, manager: BufferManager) -> Result<Self> {
        let auth = Auth::resolve(path, Reading::current())?;
        if let Some(version) = &ObjectUrl::parse(path, &auth)?.version {
            return Err(Provider::refuse_version(version));
        }
        let policy = auth.provider.upload_policy();
        let sizes = PartSizes::current(&policy)?;
        Cache::erase(path);
        let threads = setting("async_threads").and_then(|value| value.as_i64());
        Ok(Self {
            requests: Arc::new(Requests {
                requester: Requester::new(path, auth)?.for_upload(policy),
                path: path.to_owned(),
            }),
            parts: Arc::default(),
            manager,
            opener: roastedduck_function::file_system::opener(),
            sizes,
            most_active: threads
                .and_then(|threads| usize::try_from(threads).ok())
                .unwrap_or(0),
            state: Mutex::new(State {
                phase: Phase::Writing,
                length: 0,
                part: None,
                upload_id: None,
            }),
        })
    }

    /// Uploads use the settings and secrets of the client that opened the file.
    fn activate(&self) -> Option<impl Sized + use<>> {
        self.opener.clone().map(activate_opener)
    }

    fn append(&self, state: &mut State, offset: u64, bytes: &[u8]) -> Outcome<()> {
        if offset != state.length {
            return Err(io_error(format!(
                "S3 writes must be sequential: expected offset {}, got {offset}",
                state.length
            ))
            .into());
        }
        let most = self.sizes.most_bytes;
        if bytes.len() as u64 > most.saturating_sub(offset) {
            return Err(io_error(format!(
                "S3 upload exceeds the configured maximum file size of {most} bytes"
            ))
            .into());
        }
        let mut rest = bytes;
        while !rest.is_empty() {
            // The last part of a file is uploaded when the file is closed: it may be the only one.
            if let Some(part) = state.part.take_if(|part| part.is_full()) {
                self.upload(state, part)?;
            }
            let part = match &mut state.part {
                Some(part) => part,
                none => none.insert(self.allocate()?),
            };
            rest = &rest[part.append(rest)..];
        }
        state.length += bytes.len() as u64;
        Ok(())
    }

    /// The memory for the next part. When there is none, that of the parts under way will be free.
    fn allocate(&self) -> Result<Part> {
        let parts = lock(&self.parts.progress).etags.len();
        let capacity = usize::try_from(self.sizes.size(parts as u64)).map_err(io_error)?;
        loop {
            let done = lock(&self.parts.progress).done;
            match Part::new(&self.manager, capacity) {
                Err(error) if error.kind() == ErrorKind::OutOfMemory => {
                    let progress = self
                        .parts
                        .wait_while(|progress| progress.done == done && progress.active > 0);
                    if progress.done == done {
                        return Err(error);
                    }
                }
                result => return result,
            }
        }
    }

    /// Uploads `part`, on another thread if there is one.
    fn upload(&self, state: &mut State, part: Part) -> Outcome<()> {
        let upload_id = match &state.upload_id {
            Some(id) => Arc::clone(id),
            none => {
                debug_assert!(none.is_none());
                let id: Arc<str> = self.requests.initialize()?.into();
                state.upload_id = Some(Arc::clone(&id));
                id
            }
        };
        let most = self.most_active.max(1);
        let mut progress = self
            .parts
            .wait_while(|progress| progress.active >= most && progress.failure.is_none());
        Parts::check(&progress)?;
        let index = progress.etags.len();
        if index as u64 >= self.sizes.most_parts {
            return Err(io_error(format!(
                "S3 upload exceeds the configured maximum of {} multipart parts",
                self.sizes.most_parts
            ))
            .into());
        }
        progress.etags.push(None);
        progress.active += 1;
        drop(progress);
        let requests = Arc::clone(&self.requests);
        let parts = Arc::clone(&self.parts);
        let work = move || {
            let put = || requests.put_part(&upload_id, index + 1, part.bytes());
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(put))
                .unwrap_or_else(|_| Err(Error::internal("An S3 upload panicked")));
            drop(part);
            parts.finish(index, result);
        };
        let permit = if self.most_active == 0 {
            None
        } else {
            HELPER_THREADS.try_acquire()
        };
        let Some(permit) = permit else {
            work();
            return Ok(());
        };
        let opener = self.opener.clone();
        let spawned = std::thread::Builder::new()
            .name("roastedduck-s3-upload".into())
            .spawn(move || {
                let _permit = permit;
                let _opener = opener.map(activate_opener);
                work();
            });
        if let Err(error) = spawned {
            self.parts.finish(index, Err(io_error(error)));
        }
        Ok(())
    }

    fn finish(&self, state: &mut State) -> Outcome<()> {
        let part = state.part.take();
        if state.upload_id.is_none() {
            let bytes = part.as_ref().map_or(&[][..], Part::bytes);
            self.requests.put(Operation::Put, Vec::new(), bytes)?;
            return Ok(());
        }
        if let Some(part) = part {
            self.upload(state, part)?;
        }
        let mut progress = self.parts.wait_while(|progress| progress.active > 0);
        Parts::check(&progress)?;
        let etags: Option<Vec<_>> = std::mem::take(&mut progress.etags).into_iter().collect();
        drop(progress);
        match (&state.upload_id, etags) {
            (Some(upload_id), Some(etags)) => self.requests.complete(upload_id, &etags),
            _ => Err(io_error("S3 multipart upload is missing a completed part").into()),
        }
    }

    /// Ends an upload that `failure` keeps from being finished, and returns the error for it
    /// and for everything that is tried with it later.
    fn fail(&self, state: &mut State, failure: Failure) -> Error {
        state.part = None;
        // The parts under way must not arrive after the upload was aborted.
        let mut progress = self.parts.wait_while(|progress| progress.active > 0);
        let failure = progress.failure.take().unwrap_or(failure);
        drop(progress);
        let upload_id = state.upload_id.take().filter(|_| !failure.ambiguous);
        let abort_error = upload_id.and_then(|upload_id| self.requests.abort(&upload_id).err());
        let error = failure.with(abort_error);
        state.phase = Phase::Failed(error.clone());
        error
    }
}

impl FileHandle for Upload {
    fn read_at(&self, _: u64, _: &mut [u8]) -> Result<usize> {
        Err(Error::not_implemented(
            "Cannot read from a file that is open for writing",
        ))
    }

    fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<usize> {
        let _opener = self.activate();
        let mut state = lock(&self.state);
        match &state.phase {
            Phase::Writing => {}
            Phase::Finished => return Err(io_error("Cannot write to a finalized S3 upload")),
            Phase::Failed(error) => return Err(error.clone()),
            Phase::Aborted => return Err(io_error("Cannot write to an aborted S3 upload")),
        }
        match self.append(&mut state, offset, bytes) {
            Ok(()) => Ok(bytes.len()),
            Err(failure) => Err(self.fail(&mut state, failure)),
        }
    }

    fn size(&self) -> Result<u64> {
        Ok(lock(&self.state).length)
    }

    fn modified(&self) -> Result<i64> {
        Ok(0)
    }

    /// Parts are uploaded when they are full. Before that the server would refuse them.
    fn flush(&self) -> Result<()> {
        Parts::check(&lock(&self.parts.progress))
    }

    fn sync(&self) -> Result<()> {
        self.close()
    }

    fn close(&self) -> Result<()> {
        let _opener = self.activate();
        let mut state = lock(&self.state);
        match &state.phase {
            Phase::Writing => {}
            Phase::Finished => return Ok(()),
            Phase::Failed(error) => return Err(error.clone()),
            Phase::Aborted => return Err(io_error("Cannot finalize an aborted S3 upload")),
        }
        match self.finish(&mut state) {
            Ok(()) => {
                state.phase = Phase::Finished;
                Ok(())
            }
            Err(failure) => Err(self.fail(&mut state, failure)),
        }
    }

    fn abort_write(&self) -> Result<()> {
        let _opener = self.activate();
        let mut state = lock(&self.state);
        if matches!(state.phase, Phase::Finished | Phase::Aborted) {
            return Ok(());
        }
        let phase = std::mem::replace(&mut state.phase, Phase::Aborted);
        if let Phase::Failed(error) = phase {
            return Err(error);
        }
        state.part = None;
        // The parts under way must not arrive after the upload was aborted.
        let failure = self
            .parts
            .wait_while(|progress| progress.active > 0)
            .failure
            .take();
        let aborted = state
            .upload_id
            .take()
            .map_or(Ok(()), |upload_id| self.requests.abort(&upload_id));
        match failure {
            Some(failure) => Err(failure.with(aborted.err())),
            None => aborted,
        }
    }
}

impl Drop for Upload {
    /// A file that was not closed is not to appear, nor are its parts to stay behind.
    fn drop(&mut self) {
        let _ = self.abort_write();
    }
}
