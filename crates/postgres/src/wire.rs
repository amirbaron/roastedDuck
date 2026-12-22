//! One connection's protocol state: its unread input, and what the server still owes it.
//!
//! All I/O happens on the thread that needs the data, as in libpq. The rows of a result are
//! decoded straight from the input buffer.
use crate::config::Parameters;
use crate::error::{ServerError, connection_error};
use crate::transport::{Progress, Transport};
use crate::{Driver, message, tls};
use roastedduck_common::{Error, ErrorKind, Result};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// The size of the input buffer, unless one message needs more.
const INPUT_BYTES: usize = 256 * 1024;

/// What has to happen before the connection takes another statement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    Nothing,
    /// The server has not yet reported that it is ready.
    Response,
    /// The server waits for the data of a `COPY ... FROM STDIN`.
    CopyIn,
}

/// The kinds of messages that callers tell apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tag {
    RowDescription,
    ParameterDescription,
    NoData,
    DataRow,
    CommandComplete,
    EmptyQuery,
    CopyIn,
    CopyOut,
    CopyData,
    CopyDone,
    /// A statement was parsed, bound or closed.
    Step,
    Error,
    Ready,
}

pub(crate) struct Wire {
    transport: Transport,
    driver: Driver,
    cancel: tokio_postgres::CancelToken,
    parameters: Parameters,
    input: Vec<u8>,
    /// The unread bytes of `input`.
    unread: Range<usize>,
    /// The body of the last message.
    body: Range<usize>,
    output: Vec<u8>,
    pending: Pending,
    status: u8,
    closed: bool,
    /// Counts the statements, so that a result notices that it has been superseded.
    statement: u64,
}

impl std::fmt::Debug for Wire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresWire")
            .field("pending", &self.pending)
            .field("closed", &self.closed)
            .finish_non_exhaustive()
    }
}

fn interrupted(flag: Option<&AtomicBool>) -> bool {
    flag.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

impl Wire {
    pub(crate) fn new(
        transport: Transport,
        read: &[u8],
        driver: Driver,
        cancel: tokio_postgres::CancelToken,
        parameters: Parameters,
    ) -> Self {
        let mut input = vec![0; INPUT_BYTES.max(read.len())];
        input[..read.len()].copy_from_slice(read);
        Self {
            transport,
            driver,
            cancel,
            parameters,
            input,
            unread: 0..read.len(),
            body: 0..0,
            output: Vec::new(),
            pending: Pending::Nothing,
            status: b'I',
            closed: false,
            statement: 0,
        }
    }

    /// The transaction status of the last `ReadyForQuery` message: idle (`I`), in a
    /// transaction (`T`) or in a failed one (`E`).
    pub(crate) fn status(&self) -> u8 {
        self.status
    }
    pub(crate) fn is_closed(&self) -> bool {
        self.closed
    }
    pub(crate) fn statement(&self) -> u64 {
        self.statement
    }
    pub(crate) fn is_ready(&self) -> bool {
        self.pending == Pending::Nothing
    }

    /// Starts a statement: `compose` writes its messages. What is left of the previous one
    /// is read first and thrown away.
    pub(crate) fn begin(
        &mut self,
        flag: Option<&AtomicBool>,
        compose: impl FnOnce(&mut Vec<u8>),
    ) -> Result<()> {
        if self.closed {
            return Err(connection_error("no connection to the server\n"));
        }
        self.settle(flag)?;
        self.statement += 1;
        compose(&mut self.output);
        self.pending = Pending::Response;
        self.send(flag)
    }

    /// Leaves the current statement: ends a COPY that waits for data and skips results.
    pub(crate) fn settle(&mut self, flag: Option<&AtomicBool>) -> Result<()> {
        while self.pending != Pending::Nothing {
            if self.pending == Pending::CopyIn {
                self.fail_copy(flag, "COPY terminated by new PQexec")?;
            }
            self.receive(flag)?;
        }
        Ok(())
    }

    /// Ends a COPY from the client with an error, which the server then reports.
    fn fail_copy(&mut self, flag: Option<&AtomicBool>, reason: &str) -> Result<()> {
        message::copy_fail(&mut self.output, reason);
        self.pending = Pending::Response;
        self.send(flag)
    }

    pub(crate) fn copy_data(&mut self, bytes: &[u8], flag: Option<&AtomicBool>) -> Result<()> {
        message::copy_data(&mut self.output, bytes);
        self.send(flag)
    }

    pub(crate) fn finish_copy(&mut self, flag: Option<&AtomicBool>) -> Result<()> {
        message::copy_done(&mut self.output);
        self.pending = Pending::Response;
        self.send(flag)
    }

    /// Sends the composed messages. A failure is left for the next read: the server's reason
    /// for closing the connection may be waiting there.
    fn send(&mut self, flag: Option<&AtomicBool>) -> Result<()> {
        let output = std::mem::take(&mut self.output);
        let mut sent = 0;
        let mut flushed = false;
        while sent < output.len() || !flushed {
            let progress = if sent < output.len() {
                self.transport.write(&output[sent..])
            } else {
                self.transport.flush()
            };
            match progress {
                Ok(Progress::Bytes(count)) if sent < output.len() => sent += count,
                Ok(Progress::Bytes(_)) => flushed = true,
                Ok(Progress::Waiting) => {
                    if interrupted(flag) {
                        // Half a message may have been sent: the connection is of no use.
                        self.closed = true;
                        self.request_cancel();
                        return Err(interrupt());
                    }
                    // A server that is itself blocked on sending takes nothing until its
                    // messages are read.
                    self.fill()?;
                }
                Err(_) => break,
            }
        }
        self.output = output;
        self.output.clear();
        Ok(())
    }

    /// Reads what has arrived. Returns false if there was nothing within a tick.
    fn fill(&mut self) -> Result<bool> {
        if self.unread.start == self.unread.end {
            self.unread = 0..0;
        } else if self.input.len() - self.unread.end < self.input.len() / 4 {
            let length = self.unread.len();
            self.input.copy_within(self.unread.clone(), 0);
            self.unread = 0..length;
            if length * 2 > self.input.len() {
                self.input.resize(self.input.len() * 2, 0);
            }
        }
        match self.transport.read(&mut self.input[self.unread.end..]) {
            Ok(Progress::Bytes(count)) => {
                self.unread.end += count;
                Ok(true)
            }
            Ok(Progress::Waiting) => Ok(false),
            Err(error) => {
                self.closed = true;
                self.pending = Pending::Nothing;
                Err(error)
            }
        }
    }

    /// Reads until `count` unread bytes are in the buffer.
    fn need(&mut self, count: usize, flag: Option<&AtomicBool>) -> Result<()> {
        while self.unread.len() < count {
            if self.input.len() < count {
                self.input.resize(count.next_power_of_two(), 0);
            }
            if !self.fill()? && interrupted(flag) {
                self.request_cancel();
                return Err(interrupt());
            }
        }
        Ok(())
    }

    /// The next message; its content is in [`Wire::body`] until the next call. Notices and
    /// parameter changes are skipped, as nothing uses them.
    pub(crate) fn receive(&mut self, flag: Option<&AtomicBool>) -> Result<Tag> {
        loop {
            self.need(5, flag)?;
            let start = self.unread.start;
            let tag = self.input[start];
            let length = u32::from_be_bytes([
                self.input[start + 1],
                self.input[start + 2],
                self.input[start + 3],
                self.input[start + 4],
            ]) as usize;
            if length < 4 {
                self.closed = true;
                self.pending = Pending::Nothing;
                return Err(connection_error("lost synchronization with server\n"));
            }
            self.need(length + 1, flag)?;
            let start = self.unread.start;
            self.body = start + 5..start + 1 + length;
            self.unread.start = self.body.end;
            return Ok(match tag {
                b'D' => Tag::DataRow,
                b'd' => Tag::CopyData,
                b'T' => Tag::RowDescription,
                b't' => Tag::ParameterDescription,
                b'n' => Tag::NoData,
                b'C' => Tag::CommandComplete,
                b'I' => Tag::EmptyQuery,
                b'G' => {
                    self.pending = Pending::CopyIn;
                    Tag::CopyIn
                }
                b'H' => Tag::CopyOut,
                b'c' => Tag::CopyDone,
                b'1' | b'2' | b'3' => Tag::Step,
                b'E' => {
                    self.pending = Pending::Response;
                    Tag::Error
                }
                b'Z' => {
                    self.status = self.body().first().copied().unwrap_or(b'I');
                    self.pending = Pending::Nothing;
                    Tag::Ready
                }
                b'N' | b'A' | b'S' => continue,
                _ => {
                    self.closed = true;
                    self.pending = Pending::Nothing;
                    return Err(connection_error(format!(
                        "unexpected response from server; first received character was \"{}\"\n",
                        char::from(tag)
                    )));
                }
            });
        }
    }

    /// Moves on to the next message if it holds rows and has arrived completely. The input
    /// stays where it is, so ranges of it remain valid.
    pub(crate) fn next_buffered_row(&mut self) -> bool {
        let unread = &self.input[self.unread.clone()];
        let &[b'D' | b'd', a, b, c, d, ..] = unread else {
            return false;
        };
        let length = u32::from_be_bytes([a, b, c, d]) as usize;
        if length < 4 || unread.len() <= length {
            return false;
        }
        self.body = self.unread.start + 5..self.unread.start + 1 + length;
        self.unread.start = self.body.end;
        true
    }

    /// The input buffer and the range of the current message's unread content.
    pub(crate) fn input(&self) -> (&[u8], Range<usize>) {
        (&self.input, self.body.clone())
    }

    pub(crate) fn body(&self) -> &[u8] {
        &self.input[self.body.clone()]
    }

    /// Marks the first bytes of the current message as read.
    pub(crate) fn consume(&mut self, count: usize) {
        self.body.start = (self.body.start + count).min(self.body.end);
    }

    /// Marks the whole current message as read.
    pub(crate) fn finish_message(&mut self) {
        self.body.start = self.body.end;
    }

    /// The error of the current message.
    pub(crate) fn server_error(&self) -> ServerError {
        ServerError::parse(self.body())
    }

    /// Skips to the end of a failed statement and returns the error it reported. If the
    /// server closes the connection instead, that is the statement's last error.
    pub(crate) fn fail(&mut self) -> Error {
        let error = self.server_error().into_error();
        match self.settle(None) {
            Err(last) if self.closed => last,
            _ => error,
        }
    }

    /// Asks the server to cancel the running statement. A dead endpoint must not turn this
    /// into an unbounded wait.
    pub(crate) fn request_cancel(&self) {
        let cancel = async {
            if self.parameters.get("sslmode") == Some("disable") {
                let _ = self.cancel.cancel_query(tokio_postgres::NoTls).await;
            } else if let Ok(connector) = tls::connector(&self.parameters) {
                let _ = self.cancel.cancel_query(connector).await;
            }
        };
        let _ = self
            .driver
            .wait(async { tokio::time::timeout(Duration::from_secs(2), cancel).await.is_ok() });
    }
}

impl Drop for Wire {
    fn drop(&mut self) {
        if !self.closed {
            self.output.clear();
            message::terminate(&mut self.output);
            // One attempt is enough: closing the socket ends the session as well.
            let _ = self.transport.write(&self.output);
            let _ = self.transport.flush();
        }
    }
}

pub(crate) fn interrupt() -> Error {
    Error::new(ErrorKind::Interrupt, "Interrupted!")
}
