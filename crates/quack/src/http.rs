//! The small part of HTTP/1.1 the protocol needs, on blocking sockets.
//!
//! Every message is a POST whose answer comes on the same connection, so there is one
//! request at a time and nothing to multiplex. What comes from the other side is bounded
//! before memory is spent on it: the head by [`MAX_HEAD_BYTES`], the lines between chunks by
//! [`MAX_CHUNK_LINE_BYTES`], the body by the caller, and memory grows with the bytes that arrived, not with the length that was promised.

pub mod client;
pub mod server;

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};

use openssl::ssl::SslStream;

/// The longest head of a request or response.
const MAX_HEAD_BYTES: usize = 64 * 1024;

/// The longest line between the chunks of a body: its size, and extensions that nobody sends.
const MAX_CHUNK_LINE_BYTES: usize = 4 * 1024;

/// The memory a body gets before any of it arrived.
const INITIAL_BODY_BYTES: u64 = 1024 * 1024;

/// The least room to make at a time for the rest of a long body.
const ROOM_AHEAD_BYTES: u64 = 64 * 1024 * 1024;

const READ_SIZE: usize = 16 * 1024;

/// The type of every message (`application/vnd.duckdb`).
const CONTENT_TYPE: &str = "application/vnd.duckdb";

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// A connection, encrypted or not.
#[derive(Debug)]
enum Socket {
    Plain(TcpStream),
    Tls(Box<SslStream<TcpStream>>),
}

impl Socket {
    fn tcp(&self) -> &TcpStream {
        match self {
            Self::Plain(stream) => stream,
            Self::Tls(stream) => stream.get_ref(),
        }
    }
}

impl Read for Socket {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buffer),
            Self::Tls(stream) => stream.read(buffer),
        }
    }
}

impl Write for Socket {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buffer),
            Self::Tls(stream) => stream.write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            Self::Tls(stream) => stream.flush(),
        }
    }
}

/// Decides, each time a read or write made no progress for the timeout of the socket,
/// whether to go on; an error ends the exchange.
type Patience<'a> = &'a dyn Fn() -> io::Result<()>;

/// A connection with the bytes read ahead of what was asked for.
#[derive(Debug)]
struct Channel {
    socket: Socket,
    buffer: Vec<u8>,
    start: usize,
}

impl Channel {
    const fn new(socket: Socket) -> Self {
        Self {
            socket,
            buffer: Vec::new(),
            start: 0,
        }
    }

    fn buffered(&self) -> &[u8] {
        &self.buffer[self.start..]
    }

    fn consume(&mut self, count: usize) {
        self.start += count;
        if self.start == self.buffer.len() {
            self.buffer.clear();
            self.start = 0;
        }
    }

    /// Reads more bytes into the buffer; 0 at the end of the connection.
    fn fill(&mut self, patience: Patience<'_>) -> io::Result<usize> {
        self.buffer.drain(..self.start);
        self.start = 0;
        let length = self.buffer.len();
        self.buffer.resize(length + READ_SIZE, 0);
        let count = with_patience(patience, || self.socket.read(&mut self.buffer[length..]));
        self.buffer.truncate(length + *count.as_ref().unwrap_or(&0));
        count
    }

    /// Reads a line without its end, of the at most `limit` bytes left for lines.
    fn read_line(&mut self, limit: &mut usize, patience: Patience<'_>) -> io::Result<String> {
        let mut searched = 0;
        loop {
            if let Some(end) = self.buffered()[searched..].iter().position(|&byte| byte == b'\n') {
                let line = &self.buffered()[..searched + end];
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                let line = String::from_utf8_lossy(line).into_owned();
                let length = searched + end + 1;
                *limit = limit
                    .checked_sub(length)
                    .ok_or_else(|| invalid("a line is too long"))?;
                self.consume(length);
                return Ok(line);
            }
            searched = self.buffered().len();
            if searched > *limit {
                return Err(invalid("a line is too long"));
            }
            if self.fill(patience)? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
    }

    /// Reads the first line of a message and its headers.
    fn read_head(&mut self, patience: Patience<'_>) -> io::Result<Head> {
        let mut limit = MAX_HEAD_BYTES;
        let first_line = self.read_line(&mut limit, patience)?;
        let mut headers = Vec::new();
        loop {
            let line = self.read_line(&mut limit, patience)?;
            if line.is_empty() {
                return Ok(Head { first_line, headers });
            }
            let (name, value) = line
                .split_once(':')
                .ok_or_else(|| invalid("a header has no colon"))?;
            headers.push((name.to_owned(), value.trim().to_owned()));
        }
    }

    /// Reads exactly `count` more bytes of a body.
    fn read_into(&mut self, body: &mut Vec<u8>, mut count: u64, patience: Patience<'_>) -> io::Result<()> {
        let ready = self
            .buffered()
            .len()
            .min(usize::try_from(count).unwrap_or(usize::MAX));
        body.extend_from_slice(&self.buffered()[..ready]);
        self.consume(ready);
        count -= ready as u64;
        while count > 0 {
            // The length is only a promise, so there is room for as much as came so far. A body
            // that is longer than the first bytes gets more, which costs address space only, as
            // to move it for every doubling takes as long as to receive it.
            let ahead = if body.len() < INITIAL_BODY_BYTES as usize {
                INITIAL_BODY_BYTES
            } else {
                (body.len() as u64).max(ROOM_AHEAD_BYTES)
            };
            let step = count.min(ahead);
            body.reserve(step as usize);
            let before = body.len();
            // Bytes that came before a timeout are in the body already.
            with_patience(patience, || {
                (&mut self.socket)
                    .take(step - (body.len() - before) as u64)
                    .read_to_end(body)
            })?;
            let received = (body.len() - before) as u64;
            if received == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            count -= received;
        }
        Ok(())
    }

    /// Reads a body of the given framing. `limit` is asked before the body grows to a size.
    fn read_body(
        &mut self,
        framing: Framing,
        limit: &mut dyn FnMut(&[u8], u64) -> io::Result<()>,
        patience: Patience<'_>,
    ) -> io::Result<Vec<u8>> {
        let mut body = Vec::new();
        match framing {
            Framing::Length(length) => {
                let first = length.min(INITIAL_BODY_BYTES);
                self.read_into(&mut body, first, patience)?;
                limit(&body, length)?;
                self.read_into(&mut body, length - first, patience)?;
            }
            Framing::Chunked => {
                loop {
                    let line = self.read_line(&mut { MAX_CHUNK_LINE_BYTES }, patience)?;
                    let size = line.split(';').next().unwrap_or_default().trim();
                    let size = u64::from_str_radix(size, 16).map_err(|_| invalid("a chunk has no size"))?;
                    if size == 0 {
                        break;
                    }
                    limit(&body, (body.len() as u64).saturating_add(size))?;
                    self.read_into(&mut body, size, patience)?;
                    if !self
                        .read_line(&mut { MAX_CHUNK_LINE_BYTES }, patience)?
                        .is_empty()
                    {
                        return Err(invalid("a chunk is longer than its size"));
                    }
                }
                let mut trailer_limit = MAX_HEAD_BYTES;
                while !self.read_line(&mut trailer_limit, patience)?.is_empty() {}
            }
            Framing::UntilClose => loop {
                body.extend_from_slice(self.buffered());
                self.consume(self.buffered().len());
                limit(&body, body.len() as u64)?;
                if self.fill(patience)? == 0 {
                    break;
                }
            },
        }
        Ok(body)
    }

    /// Writes a head and the body behind it.
    fn send(&mut self, head: &str, body: &[u8], patience: Patience<'_>) -> io::Result<()> {
        // A small body goes into the same packet as the head.
        let joined = if body.len() <= READ_SIZE { body.len() } else { 0 };
        let mut front = Vec::with_capacity(head.len() + joined);
        front.extend_from_slice(head.as_bytes());
        front.extend_from_slice(&body[..joined]);
        for mut part in [front.as_slice(), &body[joined..]] {
            while !part.is_empty() {
                match with_patience(patience, || self.socket.write(part))? {
                    0 => return Err(io::ErrorKind::WriteZero.into()),
                    count => part = &part[count..],
                }
            }
        }
        self.socket.flush()
    }

    fn close(&self) {
        let _ = self.socket.tcp().shutdown(Shutdown::Both);
    }
}

fn is_timeout(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
}

/// Repeats `action` while it times out and `patience` allows it.
fn with_patience<T>(patience: Patience<'_>, mut action: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match action() {
            Err(error) if is_timeout(&error) => patience()?,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

/// The first line of a message and its headers.
#[derive(Debug)]
struct Head {
    first_line: String,
    headers: Vec<(String, String)>,
}

/// How the end of a body is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Framing {
    Length(u64),
    Chunked,
    UntilClose,
}

impl Head {
    /// The values of the headers of one name.
    fn values<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a str> {
        let headers = self.headers.iter();
        headers
            .filter(move |(entry, _)| entry.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.values(name).next()
    }

    /// Whether a header with a list of words has `word`.
    fn has_word(&self, name: &str, word: &str) -> bool {
        self.values(name)
            .flat_map(|value| value.split(','))
            .any(|entry| entry.trim().eq_ignore_ascii_case(word))
    }

    /// The framing the headers tell, `None` if they do not. Two ways at once are how a
    /// request is smuggled past a proxy, so they are an error.
    fn framing(&self) -> io::Result<Option<Framing>> {
        let mut lengths = self.values("content-length");
        let length = lengths.next();
        if self.header("transfer-encoding").is_some() {
            if length.is_some() || !self.has_word("transfer-encoding", "chunked") {
                return Err(invalid("the transfer encoding is not supported"));
            }
            return Ok(Some(Framing::Chunked));
        }
        let Some(text) = length else {
            return Ok(None);
        };
        if lengths.any(|other| other != text) || !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(invalid("the content length is not a number"));
        }
        let length = text
            .parse()
            .map_err(|_| invalid("the content length is not a number"))?;
        Ok(Some(Framing::Length(length)))
    }
}
