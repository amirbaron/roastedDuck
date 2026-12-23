//! A connection to a PostgreSQL server and the statements that it runs.
use crate::message::{self, Format, Parameter};
use crate::result::{Description, TextResult, affected_rows, columns, command_tag, parameter_types};
use crate::stream::RowStream;
use crate::wire::{Tag, Wire};
use crate::{Driver, config, debug};
use roastedduck_common::{Error, Result};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

#[derive(Debug)]
pub struct Session {
    driver: Driver,
    wire: Arc<Mutex<Wire>>,
    parameters: config::Parameters,
}

impl Session {
    pub(crate) fn new(driver: Driver, wire: Wire, parameters: config::Parameters) -> Self {
        Self {
            driver,
            wire: Arc::new(Mutex::new(wire)),
            parameters,
        }
    }

    fn wire(&self) -> MutexGuard<'_, Wire> {
        self.wire.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs statements and returns the result of the last one (`PQexec`).
    pub fn query(&self, sql: &str, interrupted: Option<&AtomicBool>) -> Result<TextResult> {
        debug::query(sql);
        let mut last = TextResult::default();
        self.simple(sql, interrupted, |result| last = result)?;
        Ok(last)
    }

    /// Runs statements in one round trip and returns the results that have rows.
    pub fn queries(&self, sql: &str, interrupted: Option<&AtomicBool>) -> Result<Vec<TextResult>> {
        debug::query(sql);
        let mut results = Vec::new();
        self.simple(sql, interrupted, |result| {
            if result.has_rows {
                results.push(result);
            }
        })?;
        Ok(results)
    }

    fn simple(
        &self,
        sql: &str,
        interrupted: Option<&AtomicBool>,
        mut finished: impl FnMut(TextResult),
    ) -> Result<()> {
        let mut wire = self.wire();
        wire.begin(interrupted, |output| message::query(output, sql))?;
        let mut current = TextResult::default();
        loop {
            match wire.receive(interrupted)? {
                Tag::RowDescription => {
                    current.has_rows = true;
                    current.columns = columns(wire.body())?.into_iter().map(|c| c.name).collect();
                }
                Tag::DataRow => current.push_row(wire.body())?,
                Tag::CommandComplete => {
                    current.command = command_tag(wire.body());
                    finished(std::mem::take(&mut current));
                }
                Tag::EmptyQuery => finished(TextResult::default()),
                Tag::CopyIn | Tag::CopyOut => {
                    wire.settle(interrupted)?;
                    return Err(crate::error::connection_error(String::new()));
                }
                Tag::Error => return Err(wire.fail()),
                Tag::Ready => return Ok(()),
                _ => {}
            }
        }
    }

    /// Runs one statement and streams its rows. Without parameters and in text format it is
    /// sent like the statements of [`Session::query`], and may be several statements: the
    /// rows are then those of the last one.
    pub fn rows(
        &self,
        sql: &str,
        parameters: &[Parameter],
        format: Format,
        interrupted: Option<&AtomicBool>,
    ) -> Result<RowStream> {
        debug::query(sql);
        if parameters.is_empty() && format == Format::Text {
            return self.simple_rows(sql, interrupted);
        }
        self.start(interrupted, None, |output| {
            message::parse(output, "", sql, parameters);
            message::bind(output, "", parameters, format);
        })
    }

    /// Runs a statement prepared by [`Session::prepare`] and closes it; `sql` is only shown.
    pub fn prepared_rows(
        &self,
        name: &str,
        sql: &str,
        parameters: &[Parameter],
        format: Format,
        interrupted: Option<&AtomicBool>,
    ) -> Result<RowStream> {
        debug::query(sql);
        self.start(interrupted, Some(name), |output| {
            message::bind(output, name, parameters, format);
        })
    }

    /// Runs the unnamed portal that `compose` binds, and closes the statement `close` then.
    fn start(
        &self,
        interrupted: Option<&AtomicBool>,
        close: Option<&str>,
        compose: impl FnOnce(&mut Vec<u8>),
    ) -> Result<RowStream> {
        let mut wire = self.wire();
        wire.begin(interrupted, |output| {
            compose(output);
            message::describe(output, b'P', "");
            message::execute(output);
            if let Some(name) = close {
                message::close_statement(output, name);
            }
            message::sync(output);
        })?;
        loop {
            match wire.receive(interrupted)? {
                Tag::RowDescription => {
                    let columns = columns(wire.body())?;
                    wire.finish_message();
                    return Ok(RowStream::new(&self.wire, wire.statement(), columns, false));
                }
                Tag::CommandComplete => {
                    let tag = command_tag(wire.body());
                    wire.settle(interrupted)?;
                    return Ok(RowStream::finished(&self.wire, Vec::new(), Vec::new(), &tag));
                }
                Tag::Error => return Err(wire.fail()),
                Tag::Ready => return Ok(RowStream::finished(&self.wire, Vec::new(), Vec::new(), "")),
                _ => {}
            }
        }
    }

    fn simple_rows(&self, sql: &str, interrupted: Option<&AtomicBool>) -> Result<RowStream> {
        // A semicolon inside may separate statements: only the rows of the last one count.
        let single = !sql.trim_end().trim_end_matches(';').contains(';');
        let mut wire = self.wire();
        wire.begin(interrupted, |output| message::query(output, sql))?;
        let mut described = Vec::new();
        let mut bytes = Vec::new();
        let mut last = (Vec::new(), Vec::new(), String::new());
        loop {
            match wire.receive(interrupted)? {
                Tag::RowDescription => {
                    described = columns(wire.body())?;
                    if single {
                        wire.finish_message();
                        return Ok(RowStream::new(&self.wire, wire.statement(), described, false));
                    }
                }
                Tag::DataRow => bytes.extend_from_slice(wire.body()),
                Tag::CommandComplete => {
                    let tag = command_tag(wire.body());
                    last = (std::mem::take(&mut described), std::mem::take(&mut bytes), tag);
                }
                Tag::Error => return Err(wire.fail()),
                Tag::Ready => return Ok(RowStream::finished(&self.wire, last.0, last.1, &last.2)),
                _ => {}
            }
        }
    }

    /// Prepares a statement under a name and describes it.
    pub fn prepare(&self, name: &str, sql: &str, interrupted: Option<&AtomicBool>) -> Result<Description> {
        let mut wire = self.wire();
        wire.begin(interrupted, |output| {
            message::parse(output, name, sql, &[]);
            message::describe(output, b'S', name);
            message::sync(output);
        })?;
        let mut description = Description::default();
        loop {
            match wire.receive(interrupted)? {
                Tag::ParameterDescription => description.parameters = parameter_types(wire.body())?,
                Tag::RowDescription => description.columns = columns(wire.body())?,
                Tag::Error => return Err(wire.fail()),
                Tag::Ready => return Ok(description),
                _ => {}
            }
        }
    }

    pub fn close_statement(&self, name: &str) -> Result<()> {
        let mut wire = self.wire();
        wire.begin(None, |output| {
            message::close_statement(output, name);
            message::sync(output);
        })?;
        loop {
            match wire.receive(None)? {
                Tag::Error => return Err(wire.fail()),
                Tag::Ready => return Ok(()),
                _ => {}
            }
        }
    }

    /// Starts a `COPY ... TO STDOUT` and streams its data.
    pub fn copy_out(&self, sql: &str, interrupted: Option<&AtomicBool>) -> Result<RowStream> {
        let wire = self.start_copy(sql, Tag::CopyOut, interrupted)?;
        Ok(RowStream::new(&self.wire, wire.statement(), Vec::new(), true))
    }

    /// Starts a `COPY ... FROM STDIN`.
    pub fn copy_in(&self, sql: &str, interrupted: Option<&AtomicBool>) -> Result<CopyWriter> {
        let wire = self.start_copy(sql, Tag::CopyIn, interrupted)?;
        Ok(CopyWriter {
            wire: self.wire.clone(),
            statement: wire.statement(),
        })
    }

    fn start_copy(
        &self,
        sql: &str,
        expected: Tag,
        interrupted: Option<&AtomicBool>,
    ) -> Result<MutexGuard<'_, Wire>> {
        debug::query(sql);
        let mut wire = self.wire();
        wire.begin(interrupted, |output| message::query(output, sql))?;
        loop {
            match wire.receive(interrupted)? {
                tag if tag == expected => {
                    wire.finish_message();
                    return Ok(wire);
                }
                Tag::Error => return Err(wire.fail()),
                Tag::Ready => return Err(crate::error::connection_error(String::new())),
                _ => {}
            }
        }
    }

    /// Whether the server answers the pool's health check with rows. An empty check only
    /// looks at the connection.
    pub fn ping(&self, sql: &str) -> bool {
        if self.is_closed() {
            return false;
        }
        if sql.is_empty() {
            return true;
        }
        let mut last = false;
        self.simple(sql, None, |result| last = result.has_rows).is_ok() && last
    }

    /// Whether the server is a standby, and whether transactions only read unless they say otherwise.
    pub(crate) fn access(&self) -> Result<(bool, bool)> {
        let mut rows = TextResult::default();
        self.simple(
            "SELECT pg_catalog.pg_is_in_recovery(), pg_catalog.current_setting('default_transaction_read_only')",
            None,
            |result| rows = result,
        )?;
        let is_on = |column, on| rows.get(0, column) == Some(on);
        Ok((is_on(0, "t"), is_on(1, "on")))
    }

    /// Returns the session to the state of a new one, or replaces it by a new one.
    pub fn reset(&mut self, health_check: &str) -> Result<()> {
        let status = self.wire().status();
        if matches!(status, b'T' | b'E') {
            let _ = self.simple("ROLLBACK", None, |_| {});
        }
        // DISCARD ALL must be the only statement of its message.
        if self.simple("DISCARD ALL", None, |_| {}).is_ok() {
            return Ok(());
        }
        *self = self.driver.connect(&self.parameters)?;
        if self.ping(health_check) {
            Ok(())
        } else {
            Err(Error::internal("Connection reset failure"))
        }
    }

    /// Stops a statement whose results nobody will read.
    pub fn abandon(&self) {
        let mut wire = self.wire();
        if !wire.is_closed() && !wire.is_ready() {
            wire.request_cancel();
            let _ = wire.settle(None);
        }
    }

    /// The transaction status: idle (`I`), in a transaction (`T`), in a failed one (`E`).
    pub fn status(&self) -> u8 {
        self.wire().status()
    }
    pub fn is_closed(&self) -> bool {
        self.wire().is_closed()
    }
}

/// The data of a running `COPY ... FROM STDIN`. Dropping it unfinished makes the next
/// statement of the connection end the COPY with an error.
#[derive(Debug)]
pub struct CopyWriter {
    wire: Arc<Mutex<Wire>>,
    statement: u64,
}

impl CopyWriter {
    fn wire(&self) -> Result<MutexGuard<'_, Wire>> {
        let wire = self.wire.lock().unwrap_or_else(PoisonError::into_inner);
        if wire.statement() == self.statement {
            Ok(wire)
        } else {
            Err(Error::internal("PostgreSQL connection was used during a COPY"))
        }
    }
    pub fn write(&mut self, bytes: &[u8], interrupted: Option<&AtomicBool>) -> Result<()> {
        self.wire()?.copy_data(bytes, interrupted)
    }
    /// Ends the COPY and returns the number of rows that the server stored.
    pub fn finish(self, interrupted: Option<&AtomicBool>) -> Result<i64> {
        let mut wire = self.wire()?;
        wire.finish_copy(interrupted)?;
        let mut rows = -1;
        loop {
            match wire.receive(interrupted)? {
                Tag::CommandComplete => rows = affected_rows(&command_tag(wire.body())),
                Tag::Error => return Err(wire.fail()),
                Tag::Ready => return Ok(rows),
                _ => {}
            }
        }
    }
}
