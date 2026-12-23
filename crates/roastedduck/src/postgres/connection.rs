//! A connection to the server while one transaction or scan has it
//! (`postgres_connection.cpp`).
use roastedduck_buffer::BufferManager;
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::FunctionClient;
use roastedduck_postgres::pool::Lease;
use roastedduck_postgres::{CopyWriter, Description, Format, Parameter, RowStream, Session, TextResult};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use super::logging;
use super::reader::{Cursor, ReadColumn};

/// A statement that was prepared to learn its columns (`PostgresPreparedStatement`).
#[derive(Debug)]
pub(super) struct Prepared {
    /// The connection that has it.
    connection: u64,
    name: String,
    sql: String,
    /// Whether it was closed, or runs for the only time.
    used: AtomicBool,
}

/// How a cursor turns the rows of its statement into columns.
#[derive(Clone, Copy, Debug)]
pub(super) struct ReadAs<'a> {
    pub columns: &'a [ReadColumn],
    pub text: bool,
    pub nan_as_null: bool,
}

/// A `COPY ... FROM STDIN` and what its data starts and ends with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CopyIn {
    pub sql: String,
    pub header: &'static [u8],
    pub footer: &'static [u8],
}

#[derive(Debug, Default)]
struct State {
    lease: Option<Lease>,
    /// The cursors that may still read from the connection.
    cursors: Vec<Weak<Mutex<Cursor>>>,
    /// The COPY that takes rows. Any other statement ends it.
    copy: Option<(CopyIn, CopyWriter)>,
}

impl State {
    fn session(&self) -> Result<&Session> {
        self.lease
            .as_ref()
            .ok_or_else(|| Error::internal("Postgres transaction already finished"))?
            .session()
    }
}

#[derive(Debug)]
pub(super) struct Connection {
    client: Arc<FunctionClient>,
    buffers: BufferManager,
    id: u64,
    state: Mutex<State>,
}

impl Connection {
    pub fn new(lease: Lease, client: Arc<FunctionClient>, buffers: BufferManager) -> Self {
        Self {
            client,
            buffers,
            id: lease.id(),
            state: Mutex::new(State {
                lease: Some(lease),
                ..State::default()
            }),
        }
    }

    pub fn client(&self) -> &Arc<FunctionClient> {
        &self.client
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The state once nothing is read or written on the connection any more. While the lock is
    /// held, no other thread can start a statement.
    fn idle(&self) -> Result<MutexGuard<'_, State>> {
        let mut state = self.state();
        self.finish_copy_of(&mut state)?;
        for cursor in state.cursors.drain(..).filter_map(|cursor| cursor.upgrade()) {
            lock(&cursor).materialize(&self.buffers)?;
        }
        Ok(state)
    }

    /// Runs a statement, which is logged and can be interrupted.
    fn run<T>(&self, sql: &str, run: impl FnOnce(&Session, Option<&AtomicBool>) -> Result<T>) -> Result<T> {
        let state = self.idle()?;
        self.run_locked(&state, sql, run)
    }

    fn run_locked<T>(
        &self,
        state: &State,
        sql: &str,
        run: impl FnOnce(&Session, Option<&AtomicBool>) -> Result<T>,
    ) -> Result<T> {
        let session = state.session()?;
        let interrupted = self.client.interrupt_flag();
        logging::query(&self.client, sql, || run(session, interrupted.as_deref()))
    }

    /// Runs statements and returns the result of the last one.
    pub fn query(&self, sql: &str) -> Result<TextResult> {
        self.try_query(sql)
            .map_err(|error| failure("Failed to execute query", error))
    }

    /// As [`Self::query`], with the message of the server as it is.
    pub fn try_query(&self, sql: &str) -> Result<TextResult> {
        self.run(sql, |session, interrupted| session.query(sql, interrupted))
    }

    /// Runs a statement that ends a transaction, also after an interrupt.
    pub fn end(&self, sql: &str) -> Result<()> {
        self.run(sql, |session, _| session.query(sql, None))
            .map(drop)
            .map_err(|error| failure("Failed to execute query", error))
    }

    /// Runs statements in one round trip and returns the results that have rows.
    pub fn queries(&self, sql: &str) -> Result<Vec<TextResult>> {
        self.run(sql, |session, interrupted| session.queries(sql, interrupted))
            .map_err(|error| failure("Failed to execute query", error))
    }

    /// Runs a command with parameters and returns the number of rows that it changed.
    pub fn command(&self, sql: &str, parameters: &[Parameter]) -> Result<i64> {
        self.run(sql, |session, interrupted| {
            let failed = |error| failure("Failed to execute query", error);
            let mut rows = session
                .rows(sql, parameters, Format::Text, interrupted)
                .map_err(failed)?;
            rows.buffer(interrupted)?;
            Ok(rows.affected_rows())
        })
    }

    /// Prepares a statement to learn its parameters and columns.
    pub fn prepare(&self, sql: &str) -> Result<(Prepared, Description)> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = format!("duckdb_stmt_{}", NEXT.fetch_add(1, Ordering::Relaxed));
        roastedduck_postgres::debug::print(&format!("PREPARE {name}: {sql}\n"));
        let interrupted = self.client.interrupt_flag();
        let description = self
            .idle()
            .and_then(|state| state.session()?.prepare(&name, sql, interrupted.as_deref()))
            .map_err(|error| match error.kind() {
                ErrorKind::Io => Error::binder(format!("Failed to prepare query: {}", error.raw_message())),
                _ => error,
            })?;
        let prepared = Prepared {
            connection: self.id,
            name,
            sql: sql.to_owned(),
            used: AtomicBool::new(false),
        };
        Ok((prepared, description))
    }

    /// Closes a statement of this connection that will not run.
    pub fn close(&self, prepared: &Prepared) -> Result<()> {
        if prepared.connection != self.id || prepared.used.swap(true, Ordering::Relaxed) {
            return Ok(());
        }
        let context = format!("Failed to close prepared statement \"{}\"", prepared.name);
        self.idle()
            .and_then(|state| state.session()?.close_statement(&prepared.name))
            .map_err(|error| failure(&context, error))
    }

    /// Reads the rows of a statement, which is `prepared` if that has the same text.
    pub fn read(
        &self,
        sql: &str,
        parameters: &[Parameter],
        format: Format,
        prepared: Option<&Prepared>,
        read_as: ReadAs<'_>,
    ) -> Result<Arc<Mutex<Cursor>>> {
        let reuse = prepared.filter(|prepared| {
            prepared.connection == self.id
                && prepared.sql == sql
                && !prepared.used.swap(true, Ordering::Relaxed)
        });
        if let Some(prepared) = reuse {
            let context = format!("Failed to execute prepared statement \"{}\"", prepared.name);
            return self.cursor(sql, read_as, &context, |session, interrupted| {
                let rows = session.prepared_rows(&prepared.name, sql, parameters, format, interrupted)?;
                Ok(rows.with_context(&context))
            });
        }
        if let Some(prepared) = prepared {
            self.close(prepared)?;
        }
        self.cursor(sql, read_as, "Failed to execute query", |session, interrupted| {
            session.rows(sql, parameters, format, interrupted)
        })
    }

    /// Reads the rows of a `COPY ... TO STDOUT` in binary format.
    pub fn read_copy(
        &self,
        sql: &str,
        prepared: Option<&Prepared>,
        columns: ReadAs<'_>,
    ) -> Result<Arc<Mutex<Cursor>>> {
        if let Some(prepared) = prepared {
            self.close(prepared)?;
        }
        self.cursor(sql, columns, "Failed to prepare COPY", |session, interrupted| {
            session.copy_out(sql, interrupted)
        })
    }

    /// Starts a statement with rows. The lock is held until its cursor is known: a statement of
    /// another thread would otherwise not know that rows are left on the connection.
    fn cursor(
        &self,
        sql: &str,
        read_as: ReadAs<'_>,
        context: &str,
        start: impl FnOnce(&Session, Option<&AtomicBool>) -> Result<RowStream>,
    ) -> Result<Arc<Mutex<Cursor>>> {
        let mut state = self.idle()?;
        let rows = self
            .run_locked(&state, sql, start)
            .map_err(|error| failure(context, error))?;
        let cursor = Arc::new(Mutex::new(Cursor::new(rows, read_as, &self.client)));
        state.cursors.push(Arc::downgrade(&cursor));
        Ok(cursor)
    }

    /// Gives rows to a `COPY ... FROM STDIN`, which starts with them if it is not running.
    pub fn copy_rows(&self, copy: &CopyIn, rows: &[u8]) -> Result<()> {
        let interrupted = self.client.interrupt_flag();
        let mut state = self.state();
        if !matches!(&state.copy, Some((running, _)) if running == copy) {
            drop(state);
            state = self.idle()?;
            let mut writer = self
                .run_locked(&state, &copy.sql, |session, interrupted| {
                    session.copy_in(&copy.sql, interrupted)
                })
                .map_err(|error| failure("Failed to prepare COPY", error))?;
            writer.write(copy.header, interrupted.as_deref())?;
            state.copy = Some((copy.clone(), writer));
        }
        let (_, writer) = state
            .copy
            .as_mut()
            .ok_or_else(|| Error::internal("Postgres COPY ended while rows were written"))?;
        writer.write(rows, interrupted.as_deref())
    }

    /// Ends the COPY that takes rows, if there is one.
    pub fn finish_copy(&self) -> Result<()> {
        self.finish_copy_of(&mut self.state())
    }

    fn finish_copy_of(&self, state: &mut State) -> Result<()> {
        let Some((copy, mut writer)) = state.copy.take() else {
            return Ok(());
        };
        let interrupted = self.client.interrupt_flag();
        writer.write(copy.footer, interrupted.as_deref())?;
        writer
            .finish(interrupted.as_deref())
            .map(drop)
            .map_err(|error| failure("Failed to copy data", error))
    }

    /// Gives up the scans of this connection, and a COPY that was not finished.
    pub fn close_streams(&self) {
        let (cursors, copy) = {
            let mut state = self.state();
            (std::mem::take(&mut state.cursors), state.copy.take())
        };
        drop(copy);
        for cursor in cursors.into_iter().filter_map(|cursor| cursor.upgrade()) {
            lock(&cursor).close();
        }
    }

    /// Ends the use of the connection.
    pub fn release(&self) -> Option<Lease> {
        self.close_streams();
        self.state().lease.take()
    }
}

pub(super) fn lock(cursor: &Mutex<Cursor>) -> MutexGuard<'_, Cursor> {
    cursor.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The extension throws what the server reports as `std::runtime_error`, which is an Invalid
/// Error. The query is not part of the message, as it can hold values of the user. Other
/// errors, such as an interrupt, stay what they are.
pub(super) fn failure(context: &str, error: Error) -> Error {
    if error.kind() != ErrorKind::Io {
        return error;
    }
    Error::new(ErrorKind::Invalid, format!("{context}: {}", error.raw_message()))
}
