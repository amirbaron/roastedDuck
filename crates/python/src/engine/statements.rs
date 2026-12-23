//! The statements of one SQL string, run in order as the engine's `Query` runs them.
//!
//! Each statement is parsed only once the ones before it ran, and the engine expands it, a
//! `PRAGMA` for example, when it is submitted.

use super::connection::{InterruptCheck, Session};
use super::result::{Format, StatementResult};
use crate::error::Result;
use roastedduck::{ParameterValues, SqlStatement, StatementIterator, StatementReturnType};
use roastedduck_common::Error;
use std::sync::Arc;

pub struct StatementGroup {
    session: Arc<Session>,
    /// The text the statements came from, which the location of an error refers to.
    query: Vec<u8>,
    /// Whether an error aborts an explicit transaction, as one of a statement that runs does.
    aborts_transaction: bool,
    /// None for a group of one statement parsed earlier, which is in `upcoming`.
    iterator: Option<StatementIterator<'static>>,
    /// Parsed by `first`, not yet returned by `next`.
    upcoming: Option<SqlStatement>,
    kept: Option<Arc<StatementResult>>,
}

impl StatementGroup {
    /// The statements of `sql`. Without `aborts_transaction` a parse error leaves the active
    /// transaction valid, explicit or the autocommit one of an open result.
    pub fn new(session: &Arc<Session>, sql: &str, aborts_transaction: bool) -> Result<Self> {
        let mut connection = session.lock();
        // Splitting the text into tokens fails here, and that error has a place in the text too.
        let iterator = connection
            .parse_statements(sql.as_bytes(), aborts_transaction)
            .map_err(|error| connection.statement_error(error, sql.as_bytes(), false))?
            .into_owned();
        drop(connection);
        Ok(Self {
            session: Arc::clone(session),
            query: sql.as_bytes().to_vec(),
            aborts_transaction,
            iterator: Some(iterator),
            upcoming: None,
            kept: None,
        })
    }

    /// A group of one statement parsed earlier.
    pub fn of_statement(session: &Arc<Session>, statement: SqlStatement) -> Self {
        Self {
            session: Arc::clone(session),
            query: statement.query.as_bytes().to_vec(),
            aborts_transaction: true,
            iterator: None,
            upcoming: Some(statement),
            kept: None,
        }
    }

    /// The first statement, parsed but not run; None for a group without statements. Only before
    /// `next`.
    pub fn first(&mut self) -> Result<Option<&SqlStatement>> {
        if self.upcoming.is_none() {
            self.upcoming = self.parse()?;
        }
        Ok(self.upcoming.as_ref())
    }

    /// The next statement, parsed but not run; None when none is left.
    pub fn next(&mut self) -> Result<Option<SqlStatement>> {
        match self.upcoming.take() {
            Some(statement) => Ok(Some(statement)),
            None => self.parse(),
        }
    }

    fn parse(&mut self) -> Result<Option<SqlStatement>> {
        let Some(iterator) = &mut self.iterator else {
            return Ok(None);
        };
        let _claim = self.session.claim()?;
        let parsed = iterator.next_statement(&mut self.session.lock());
        parsed.map_err(|error| self.fail_claimed(error).into())
    }

    /// Whether more text follows. Never parses it: the statement before it runs first.
    fn has_more(&self) -> bool {
        self.upcoming.is_some() || self.iterator.as_ref().is_some_and(StatementIterator::has_more)
    }

    /// Runs the statement and every one after it but the last, which it returns unrun; None when
    /// the text after the statements it ran holds no statement.
    pub fn run_all_but_last(
        &mut self,
        mut statement: SqlStatement,
        check: InterruptCheck<'_>,
    ) -> Result<Option<SqlStatement>> {
        while self.has_more() {
            if !statement.named_param_map.is_empty() {
                // Parsed first, so that a syntax error in the next statement wins.
                self.next()?;
                return Err(self.fail(Error::not_implemented(
                    "Prepared parameters are only supported for the last statement, please split your query up into separate 'execute' calls if you want to use prepared parameters",
                )));
            }
            {
                // One claim to the end of the run: no other call finds the statement pending.
                let _claim = self.session.claim()?;
                let result =
                    self.session
                        .submit_claimed(statement, ParameterValues::default(), Format::Chunks)?;
                self.release_if_replaced(&result);
                result.retain_claimed(check)?;
                self.keep(result);
            }
            match self.next()? {
                Some(next) => statement = next,
                None => return Ok(None),
            }
        }
        Ok(Some(statement))
    }

    /// Called once a statement is submitted and before it runs: one known to return rows replaces
    /// the kept result, which is dropped now so that two are never held at once.
    pub fn release_if_replaced(&mut self, result: &StatementResult) {
        if result
            .metadata_if_available()
            .is_some_and(|metadata| metadata.return_type == StatementReturnType::QueryResult)
        {
            self.kept = None;
        }
    }

    fn keep(&mut self, result: Arc<StatementResult>) {
        let returns_rows = |result: &StatementResult| {
            result
                .metadata_if_available()
                .is_some_and(|metadata| metadata.return_type == StatementReturnType::QueryResult)
        };
        if self.kept.as_ref().is_some_and(|kept| returns_rows(kept)) && !returns_rows(&result) {
            return;
        }
        self.kept = Some(result);
    }

    /// The result of the group, given the last statement's: that of the last statement that
    /// returns rows, or of the last statement when none does.
    pub fn choose(mut self, last: Option<Arc<StatementResult>>) -> Option<Arc<StatementResult>> {
        if let Some(last) = last {
            self.keep(last);
        }
        self.kept
    }

    /// The error for parameters given to a group whose text after the statements that ran held no
    /// statement.
    pub fn refuse_parameters(&self) -> crate::error::Failure {
        self.fail(Error::invalid_input(
            "Parameters were given, but the last statement of the query takes none",
        ))
    }

    /// An error that ends the group before the engine ran the statement it concerns, as the
    /// engine's `Query` reports it.
    fn fail(&self, error: Error) -> crate::error::Failure {
        match self.session.claim() {
            Ok(_claim) => self.fail_claimed(error).into(),
            Err(refusal) => refusal.into(),
        }
    }

    fn fail_claimed(&self, error: Error) -> Error {
        self.session
            .lock()
            .statement_error(error, &self.query, self.aborts_transaction)
    }
}
