//! The socket of an established connection, read and written on the calling thread.
use crate::error::{CLOSED, connection_error};
use crate::tls;
use roastedduck_common::{Error, Result};
use std::io::{ErrorKind, Read, Write};
use std::time::Duration;
use tokio_postgres::{MaybeTlsStream, StdSocket};

/// How long a read or write waits before the caller looks at its interrupt flag again.
const TICK: Duration = Duration::from_millis(20);

pub(crate) enum Transport {
    Plain(Socket),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, Socket>>),
}

pub(crate) struct Socket(StdSocket);

/// The outcome of one read or write that did not fail.
pub(crate) enum Progress {
    Bytes(usize),
    /// Nothing happened within a tick.
    Waiting,
}

impl Socket {
    fn new(socket: tokio_postgres::Socket) -> std::io::Result<Self> {
        let socket = socket.into_std()?;
        match &socket {
            StdSocket::Tcp(stream) => {
                stream.set_nonblocking(false)?;
                stream.set_read_timeout(Some(TICK))?;
                stream.set_write_timeout(Some(TICK))?;
            }
            StdSocket::Unix(stream) => {
                stream.set_nonblocking(false)?;
                stream.set_read_timeout(Some(TICK))?;
                stream.set_write_timeout(Some(TICK))?;
            }
        }
        Ok(Self(socket))
    }
}

impl Read for Socket {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match &mut self.0 {
            StdSocket::Tcp(stream) => stream.read(buffer),
            StdSocket::Unix(stream) => stream.read(buffer),
        }
    }
}

impl Write for Socket {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        match &mut self.0 {
            StdSocket::Tcp(stream) => stream.write(bytes),
            StdSocket::Unix(stream) => stream.write(bytes),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Transport {
    /// Must be called on the runtime that the stream belongs to.
    pub(crate) fn new(stream: MaybeTlsStream<tokio_postgres::Socket, tls::Stream>) -> Result<Self> {
        match stream {
            MaybeTlsStream::Raw(socket) => Socket::new(socket).map(Self::Plain),
            MaybeTlsStream::Tls(stream) => {
                let (socket, session) = stream.into_parts();
                Socket::new(socket)
                    .map(|socket| Self::Tls(Box::new(rustls::StreamOwned::new(session, socket))))
            }
        }
        .map_err(|error| receive_error(&error))
    }

    pub(crate) fn read(&mut self, buffer: &mut [u8]) -> Result<Progress> {
        let result = match self {
            Self::Plain(socket) => socket.read(buffer),
            Self::Tls(stream) => stream.read(buffer),
        };
        match result {
            Ok(0) if matches!(self, Self::Tls(_)) => Err(connection_error(format!(
                "SSL connection has been closed unexpectedly\n{CLOSED}"
            ))),
            Ok(0) => Err(connection_error(CLOSED)),
            Ok(count) => Ok(Progress::Bytes(count)),
            Err(error) if waits(&error) => Ok(Progress::Waiting),
            Err(error) => Err(receive_error(&error)),
        }
    }

    pub(crate) fn write(&mut self, bytes: &[u8]) -> std::io::Result<Progress> {
        let result = match self {
            Self::Plain(socket) => socket.write(bytes),
            Self::Tls(stream) => stream.write(bytes),
        };
        progress(result)
    }

    /// Hands buffered TLS records to the socket.
    pub(crate) fn flush(&mut self) -> std::io::Result<Progress> {
        match self {
            Self::Plain(_) => Ok(Progress::Bytes(0)),
            Self::Tls(stream) => progress(stream.flush().map(|()| 0)),
        }
    }
}

fn progress(result: std::io::Result<usize>) -> std::io::Result<Progress> {
    match result {
        Ok(count) => Ok(Progress::Bytes(count)),
        Err(error) if waits(&error) => Ok(Progress::Waiting),
        Err(error) => Err(error),
    }
}

fn waits(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
    )
}

fn receive_error(error: &std::io::Error) -> Error {
    match error.kind() {
        ErrorKind::ConnectionReset | ErrorKind::BrokenPipe => connection_error(CLOSED),
        ErrorKind::UnexpectedEof => connection_error("SSL SYSCALL error: EOF detected\n"),
        _ => connection_error(format!("could not receive data from server: {error}\n")),
    }
}
