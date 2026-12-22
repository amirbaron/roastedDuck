//! The server's side of a transaction of the engine (`postgres_transaction.cpp`).
use roastedduck_buffer::BufferManager;
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::FunctionClient;
use roastedduck_postgres::TextResult;
use roastedduck_postgres::pool::Lease;
use roastedduck_storage::transaction::TransactionParticipant;
use std::any::Any;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use super::catalog::PgCatalog;
use super::catalog::tables::TableSet;
use super::connection::Connection;
use super::row_id::RowTables;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Progress {
    NotStarted,
    Started,
    Finished,
}

#[derive(Debug)]
struct State {
    progress: Progress,
    /// The markers of the table sets that were loaded here. They hold for others only once
    /// this transaction commits.
    signatures: Vec<(Arc<TableSet>, String)>,
    temporary_schema: Option<String>,
    /// The tables behind the row ids of each relation that a statement has changed.
    row_tables: HashMap<String, Arc<RowTables>>,
    /// Whether a statement changed the server's catalog.
    changed_catalog: bool,
}

#[derive(Debug)]
pub(crate) struct PgTransaction {
    id: u64,
    connection: Connection,
    begin: String,
    read_only: bool,
    state: Mutex<State>,
}

impl PgTransaction {
    pub fn new(
        lease: Lease,
        client: Arc<FunctionClient>,
        buffers: BufferManager,
        isolation: &str,
        read_only: bool,
    ) -> Arc<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Arc::new(Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            connection: Connection::new(lease, client, buffers),
            begin: begin(isolation, read_only),
            read_only,
            state: Mutex::new(State {
                progress: Progress::NotStarted,
                signatures: Vec::new(),
                temporary_schema: None,
                row_tables: HashMap::new(),
                changed_catalog: false,
            }),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn id(&self) -> u64 {
        self.id
    }

    pub(super) fn client(&self) -> &Arc<FunctionClient> {
        self.connection.client()
    }

    pub(super) fn row_tables(&self, relation: &str) -> Arc<RowTables> {
        let mut state = self.state();
        state.row_tables.entry(relation.to_owned()).or_default().clone()
    }

    pub(super) fn is_started(&self) -> bool {
        self.state().progress == Progress::Started
    }

    /// Whether this call starts the transaction, which the caller has to tell the server.
    fn starts_now(&self) -> bool {
        let mut state = self.state();
        if state.progress != Progress::NotStarted {
            return false;
        }
        state.progress = Progress::Started;
        true
    }

    /// The connection, in the transaction.
    pub(super) fn connection(&self) -> Result<&Connection> {
        if self.starts_now() {
            self.connection.query(&self.begin)?;
        }
        Ok(&self.connection)
    }

    /// The connection for a statement that cannot run in a transaction.
    pub(super) fn connection_without_transaction(&self) -> Result<&Connection> {
        let reason = if self.is_started() {
            "if a Transaction already started"
        } else if self.read_only {
            "in Read Only Mode"
        } else {
            return Ok(&self.connection);
        };
        Err(Error::new(
            ErrorKind::Invalid,
            format!("Execution without a Transaction is not possible {reason}"),
        ))
    }

    /// `sql`, behind the start of the transaction if this is its first statement: that saves
    /// a round trip.
    fn in_transaction(&self, sql: &str) -> String {
        if self.starts_now() {
            format!("{};\n{sql}", self.begin)
        } else {
            sql.to_owned()
        }
    }

    pub(super) fn query(&self, sql: &str) -> Result<TextResult> {
        self.connection.query(&self.in_transaction(sql))
    }

    /// Runs a statement that changes the server's catalog.
    pub(super) fn define(&self, sql: &str) -> Result<()> {
        self.state().changed_catalog = true;
        self.query(sql).map(drop)
    }

    pub(super) fn changed_catalog(&self) -> bool {
        self.state().changed_catalog
    }

    /// Runs statements in one round trip and returns the results that have rows.
    pub(super) fn queries(&self, sql: &str) -> Result<Vec<TextResult>> {
        self.connection.queries(&self.in_transaction(sql))
    }

    pub(super) fn stage_signature(&self, tables: Arc<TableSet>, signature: String) {
        let mut state = self.state();
        state.signatures.retain(|(known, _)| !Arc::ptr_eq(known, &tables));
        state.signatures.push((tables, signature));
    }

    pub(super) fn staged_signature(&self, tables: &TableSet) -> Option<String> {
        let state = self.state();
        let mut staged = state.signatures.iter();
        staged
            .find(|(known, _)| std::ptr::eq(Arc::as_ptr(known), tables))
            .map(|(_, signature)| signature.clone())
    }

    /// The schema that `pg_temp` stands for on this connection. A connection has none before
    /// its first temporary table.
    pub(super) fn temporary_schema(&self) -> Result<String> {
        const FIND: &str = "SELECT nspname FROM pg_namespace WHERE oid = pg_my_temp_schema();";
        if let Some(schema) = &self.state().temporary_schema {
            return Ok(schema.clone());
        }
        let mut found = self.query(FIND)?;
        if found.is_empty() {
            self.query("CREATE TEMPORARY TABLE __internal_temporary_table(i INTEGER)")?;
            found = self.query(FIND)?;
        }
        let schema = found
            .get(0, 0)
            .ok_or_else(|| Error::binder("Could not find temporary schema pg_temp_NNN for this connection"))?
            .to_owned();
        self.state().temporary_schema = Some(schema.clone());
        Ok(schema)
    }

    fn finish(&self, sql: &str) -> Result<Vec<(Arc<TableSet>, String)>> {
        let (progress, signatures) = {
            let mut state = self.state();
            let progress = std::mem::replace(&mut state.progress, Progress::Finished);
            (progress, std::mem::take(&mut state.signatures))
        };
        // The rest of a scan that was not read to its end is of no use any more.
        self.connection.close_streams();
        let ended = if progress == Progress::Started {
            self.connection.end(sql)
        } else {
            Ok(())
        };
        drop(self.connection.release());
        ended.map(|()| signatures)
    }
}

/// The statement that starts a transaction (`GetBeginTransactionQuery`).
pub(super) fn begin(isolation: &str, read_only: bool) -> String {
    let access = if read_only { " READ ONLY" } else { "" };
    format!("BEGIN TRANSACTION ISOLATION LEVEL {isolation}{access}")
}

#[derive(Debug)]
pub(super) struct Participant {
    pub transaction: Arc<PgTransaction>,
    pub catalog: Weak<PgCatalog>,
}

impl TransactionParticipant for Participant {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn commit(&self) -> Result<()> {
        for (tables, signature) in self.transaction.finish("COMMIT")? {
            tables.set_signature(signature);
        }
        Ok(())
    }
    fn rollback(&self) -> Result<()> {
        // The cached entries show changes that will not have happened.
        if self.transaction.changed_catalog()
            && let Some(catalog) = self.catalog.upgrade()
        {
            catalog.clear_cache();
        }
        self.transaction.finish("ROLLBACK").map(drop)
    }
}
