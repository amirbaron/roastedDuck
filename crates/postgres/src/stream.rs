//! Rows that are read as they arrive.
use crate::result::{Column, affected_rows, command_tag};
use crate::rows::{Batch, RowFields, Split, check_header, out_of_buffer};
use crate::wire::{Tag, Wire};
use roastedduck_common::{Error, ErrorKind, Result};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};

#[derive(Debug)]
enum Source {
    /// The rows are on the connection, which has not run another statement since.
    Connection,
    /// The rest of the rows was read into memory, to free the connection.
    Memory {
        bytes: Vec<u8>,
        position: usize,
    },
    End,
}

/// What a failure is called that shows while rows are read.
#[derive(Debug)]
enum Failure {
    /// DuckDB reads the data of a COPY piece by piece.
    Copy,
    /// It has all rows of a query before it reads the first, so the statement has failed.
    Statement(String),
}

impl Failure {
    /// The error for what the server has `reported`, or for a connection that is lost.
    fn error(&self, error: Error, reported: bool) -> Error {
        if error.kind() != ErrorKind::Io {
            return error;
        }
        let (kind, context) = match self {
            Self::Copy if reported => (ErrorKind::Io, "Failed to fetch header for COPY"),
            Self::Copy => (ErrorKind::Io, "Unable to read binary COPY data from Postgres"),
            Self::Statement(context) => (ErrorKind::Invalid, context.as_str()),
        };
        Error::new(kind, format!("{context}: {}", error.raw_message()))
    }
}

/// The rows of a query or of a `COPY ... TO STDOUT` in binary format.
#[derive(Debug)]
pub struct RowStream {
    wire: Arc<Mutex<Wire>>,
    statement: u64,
    columns: Vec<Column>,
    source: Source,
    /// Whether the header of COPY data comes next.
    header: bool,
    fields: RowFields,
    affected_rows: i64,
    failure: Failure,
}

impl RowStream {
    pub(crate) fn new(wire: &Arc<Mutex<Wire>>, statement: u64, columns: Vec<Column>, header: bool) -> Self {
        Self {
            wire: wire.clone(),
            statement,
            columns,
            source: Source::Connection,
            header,
            fields: RowFields::default(),
            affected_rows: -1,
            failure: if header {
                Failure::Copy
            } else {
                Failure::Statement("Failed to execute query".into())
            },
        }
    }

    /// Names the statement in the error of a query that fails while its rows are read.
    #[must_use]
    pub fn with_context(mut self, context: &str) -> Self {
        if let Failure::Statement(current) = &mut self.failure {
            context.clone_into(current);
        }
        self
    }

    /// Rows that have been read completely.
    pub(crate) fn finished(wire: &Arc<Mutex<Wire>>, columns: Vec<Column>, bytes: Vec<u8>, tag: &str) -> Self {
        Self {
            source: Source::Memory { bytes, position: 0 },
            affected_rows: affected_rows(tag),
            ..Self::new(wire, 0, columns, false)
        }
    }

    /// The columns of a query; a COPY does not describe its columns.
    pub fn columns(&self) -> &[Column] {
        &self.columns
    }
    /// The number of rows that a finished command changed, or -1.
    pub fn affected_rows(&self) -> i64 {
        self.affected_rows
    }

    /// Passes up to `limit` rows of `columns` fields to `decode`: those that have arrived,
    /// or else the next ones. Returns their number, which is 0 at the end of the rows.
    pub fn next_batch(
        &mut self,
        columns: usize,
        limit: usize,
        interrupted: Option<&AtomicBool>,
        decode: impl FnOnce(Batch<'_>) -> Result<()>,
    ) -> Result<usize> {
        self.fields.reset(columns);
        let mut decode = Some(decode);
        let mut finish = |fields: &RowFields, bytes: &[u8]| {
            if let Some(decode) = decode.take() {
                decode(fields.batch(bytes))?;
            }
            Ok(fields.rows())
        };
        match &mut self.source {
            Source::End => Ok(0),
            Source::Memory { bytes, position } => {
                if self.header && !bytes.is_empty() {
                    *position = check_header(bytes)?;
                    self.header = false;
                }
                match self.fields.split(bytes, *position, limit)? {
                    Split::At(end) if self.fields.rows() < limit && end < bytes.len() => {
                        return Err(out_of_buffer("ReadInteger"));
                    }
                    Split::At(end) => *position = end,
                    Split::End => *position = bytes.len(),
                }
                if self.fields.rows() == 0 {
                    self.source = Source::End;
                    return Ok(0);
                }
                finish(&self.fields, bytes)
            }
            Source::Connection => {
                let mut wire = self.wire.lock().unwrap_or_else(PoisonError::into_inner);
                check_statement(&wire, self.statement)?;
                loop {
                    if wire.body().is_empty()
                        && !next_data(&mut wire, &mut self.affected_rows, &self.failure, interrupted)?
                    {
                        self.source = Source::End;
                        return Ok(0);
                    }
                    if self.header {
                        let count = check_header(wire.body())?;
                        wire.consume(count);
                        self.header = false;
                    }
                    loop {
                        let (bytes, body) = wire.input();
                        match self.fields.split(&bytes[..body.end], body.start, limit)? {
                            Split::At(end) if self.fields.rows() < limit && end < body.end => {
                                return Err(out_of_buffer("ReadInteger"));
                            }
                            Split::At(end) => wire.consume(end - body.start),
                            Split::End => wire.finish_message(),
                        }
                        // Messages that are already here can be read without moving the input.
                        if self.fields.rows() >= limit || !wire.next_buffered_row() {
                            break;
                        }
                    }
                    if self.fields.rows() > 0 {
                        return finish(&self.fields, wire.input().0);
                    }
                }
            }
        }
    }

    /// Reads the remaining rows into memory, so that the connection can be used again.
    pub fn buffer(&mut self, interrupted: Option<&AtomicBool>) -> Result<()> {
        if !matches!(self.source, Source::Connection) {
            return Ok(());
        }
        let mut wire = self.wire.lock().unwrap_or_else(PoisonError::into_inner);
        check_statement(&wire, self.statement)?;
        let mut bytes = wire.body().to_vec();
        wire.finish_message();
        while next_data(&mut wire, &mut self.affected_rows, &self.failure, interrupted)? {
            bytes.extend_from_slice(wire.body());
            wire.finish_message();
        }
        drop(wire);
        self.source = Source::Memory { bytes, position: 0 };
        Ok(())
    }

    /// Whether the rows are still on the connection.
    pub fn uses_connection(&self) -> bool {
        matches!(self.source, Source::Connection)
    }
}

fn check_statement(wire: &Wire, statement: u64) -> Result<()> {
    if wire.statement() == statement {
        Ok(())
    } else {
        Err(Error::internal(
            "PostgreSQL connection was used while its rows were being read",
        ))
    }
}

/// Receives the next message with rows. Returns false at the end of the statement.
fn next_data(
    wire: &mut Wire,
    affected: &mut i64,
    failure: &Failure,
    interrupted: Option<&AtomicBool>,
) -> Result<bool> {
    if wire.is_ready() {
        return Ok(false);
    }
    loop {
        let tag = wire
            .receive(interrupted)
            .map_err(|error| failure.error(error, false))?;
        match tag {
            Tag::DataRow | Tag::CopyData => return Ok(true),
            Tag::CommandComplete => *affected = affected_rows(&command_tag(wire.body())),
            Tag::Error => {
                let first = wire.server_error().into_error();
                let last = wire.fail();
                let error = if matches!(failure, Failure::Copy) {
                    first
                } else {
                    last
                };
                return Err(failure.error(error, true));
            }
            Tag::Ready => {
                wire.finish_message();
                return Ok(false);
            }
            _ => {}
        }
    }
}
