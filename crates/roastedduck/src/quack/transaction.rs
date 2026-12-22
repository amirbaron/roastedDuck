//! The part of a transaction that happens at an attached server (`QuackTransaction`).

use std::any::Any;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use roastedduck_catalog::Transaction;
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::FunctionClient;
use roastedduck_storage::transaction::TransactionParticipant;

use super::catalog::QuackCatalog;
use super::client::Caller;

/// How long a `ROLLBACK` may take. It goes out after a cancelled query as well, so nothing else
/// ends it.
const ROLLBACK_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub(super) struct RemoteTransaction {
    catalog: Arc<QuackCatalog>,
    client: Arc<FunctionClient>,
    /// The version of the catalog when the transaction first used it.
    start_version: u64,
    state: Mutex<State>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Nothing needs a transaction at the server yet.
    Local,
    /// `BEGIN` went out, but no good answer came.
    Uncertain,
    Remote,
}

#[derive(Debug)]
struct Participant(Arc<RemoteTransaction>);

impl RemoteTransaction {
    /// What `transaction` does at the server of `catalog`.
    pub(super) fn of(
        catalog: Arc<QuackCatalog>,
        client: &Arc<FunctionClient>,
        transaction: &Transaction,
    ) -> Result<Arc<Self>> {
        let name = catalog.name()?;
        let participant = transaction.participant(&name, || {
            Ok(Arc::new(Participant(Arc::new(Self {
                start_version: catalog.version(),
                catalog,
                client: Arc::clone(client),
                state: Mutex::new(State::Local),
            }))))
        })?;
        participant
            .as_any()
            .downcast_ref::<Participant>()
            .map(|participant| Arc::clone(&participant.0))
            .ok_or_else(|| Error::internal("a Quack catalog with the transaction of another catalog"))
    }

    /// The same for the transaction that `client` is in.
    pub(super) fn current(catalog: Arc<QuackCatalog>, client: &Arc<FunctionClient>) -> Result<Arc<Self>> {
        let transaction = client
            .active_transaction()
            .and_then(|transaction| transaction.downcast::<Transaction>().ok())
            .ok_or_else(|| Error::internal("a Quack catalog is used outside of a transaction"))?;
        Self::of(catalog, client, &transaction)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send(&self, caller: &Caller, sql: &str) -> Result<()> {
        self.catalog.connection().execute(caller, sql.into()).map(drop)
    }

    /// Starts the transaction at the server as well (`ForceStart`).
    pub(super) fn begin(&self) -> Result<()> {
        // Other threads of the query must not get ahead of the `BEGIN`, so they wait for it.
        let mut state = self.state();
        if *state != State::Remote {
            *state = State::Uncertain;
            self.send(&Caller::of(&self.client), "BEGIN TRANSACTION")?;
            *state = State::Remote;
        }
        Ok(())
    }

    /// Runs a statement in the transaction that changes the catalog of the server.
    pub(super) fn change_catalog(&self, sql: ByteString) -> Result<()> {
        self.begin()?;
        let result = self.catalog.connection().execute(&Caller::of(&self.client), sql);
        self.catalog.invalidate();
        result.map(drop)
    }

    fn end(&self) -> State {
        std::mem::replace(&mut *self.state(), State::Local)
    }

    fn send_rollback(&self) -> Result<()> {
        self.send(
            &Caller::of(&self.client).tidying_for(ROLLBACK_TIMEOUT),
            "ROLLBACK",
        )
    }
}

impl TransactionParticipant for Participant {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn commit(&self) -> Result<()> {
        let transaction = &self.0;
        if transaction.end() == State::Local {
            return Ok(());
        }
        let result = transaction.send(&Caller::of(&transaction.client), "COMMIT");
        if result.is_err() {
            // The server ends a transaction it cannot commit. But if nobody waited for the
            // answer, it may not even have started to.
            let _ = transaction.send_rollback();
            transaction
                .catalog
                .invalidate_if_changed_since(transaction.start_version);
        }
        result
    }

    fn rollback(&self) -> Result<()> {
        let transaction = &self.0;
        let result = match transaction.end() {
            State::Local => Ok(()),
            // The server may have no transaction to end.
            State::Uncertain => {
                let _ = transaction.send_rollback();
                Ok(())
            }
            State::Remote => transaction.send_rollback(),
        };
        transaction
            .catalog
            .invalidate_if_changed_since(transaction.start_version);
        result
    }
}
