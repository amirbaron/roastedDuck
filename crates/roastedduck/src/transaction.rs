use std::sync::Arc;

use roastedduck_catalog::{Transaction, TransactionManager};
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::FunctionClient;
use roastedduck_storage::transaction::CommitCheckpoint;

/// Binding leaves an aborted synthetic transaction for its owning query to roll back.
#[derive(Debug, Clone, Copy)]
pub(crate) enum StatementEnd {
    Client,
    Query { allow_invalidation: bool },
}

/// A connection's transaction state (DuckDB's `TransactionContext`).
///
/// Outside `BEGIN … COMMIT` every statement runs in its own auto-committed transaction.
/// A failed statement inside an explicit transaction invalidates it until `ROLLBACK`.
#[derive(Debug)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "Independent transaction flags matching TransactionContext and TransactionInfo"
)]
pub(crate) struct TransactionContext {
    manager: Arc<TransactionManager>,
    current: Option<Arc<Transaction>>,
    auto_commit: bool,
    invalidated: bool,
    /// The error that invalidated the transaction (`ValidChecker::InvalidatedMessage`).
    invalidated_message: roastedduck_common::ByteString,
    /// `BEGIN TRANSACTION READ ONLY`.
    read_only: bool,
    invalidation_policy: roastedduck_ast::TransactionInvalidationPolicy,
    auto_rollback: bool,
    /// The connection's function state, which sees the binder's context of the open
    /// transaction until the transaction ends.
    client: Arc<FunctionClient>,
}

fn transaction_error(message: &'static str) -> Error {
    Error::new(ErrorKind::Transaction, message)
}

/// A failed commit (`TransactionContext::Commit`): fatal and internal errors pass
/// through, the others become "Failed to commit: ...".
fn commit_error(error: Error) -> Error {
    if matches!(error.kind(), ErrorKind::Fatal | ErrorKind::Internal) {
        return error;
    }
    Error::new(
        ErrorKind::Transaction,
        format!("Failed to commit: {}", error.raw_message()),
    )
}

impl TransactionContext {
    pub fn new(manager: Arc<TransactionManager>, client: Arc<FunctionClient>) -> Self {
        Self {
            manager,
            current: None,
            auto_commit: true,
            invalidated: false,
            invalidated_message: roastedduck_common::ByteString::new(),
            read_only: false,
            invalidation_policy: roastedduck_ast::TransactionInvalidationPolicy::StandardPolicy,
            auto_rollback: false,
            client,
        }
    }

    /// Ends the open transaction's time as the current one: functions no longer see its
    /// context.
    fn take_current(&mut self) -> Option<Arc<Transaction>> {
        self.client.set_transaction_context(None);
        self.client.set_active_transaction(None, false);
        self.current.take()
    }

    /// Whether the explicit transaction was started read-only.
    pub fn is_read_only(&self) -> bool {
        self.read_only && !self.auto_commit
    }

    /// Whether no explicit transaction is open.
    pub fn is_auto_commit(&self) -> bool {
        self.auto_commit
    }

    /// `TransactionContext::SetAutoCommit`: whether the current transaction commits when a
    /// statement ends. The `explain_sql` verifications keep the transaction of their
    /// EXPLAIN open for the statement they verify.
    pub fn set_auto_commit(&mut self, value: bool) {
        self.auto_commit = value;
    }

    /// The error of statements run in an aborted transaction (DuckDB's
    /// `ErrorManager::InvalidatedTransaction`).
    pub fn aborted_error() -> Error {
        transaction_error("Current transaction is aborted (please ROLLBACK)")
    }

    /// Whether a transaction is open (explicit, or an auto-commit one mid-statement).
    pub fn has_current(&self) -> bool {
        self.current.is_some()
    }

    /// Whether a failed statement aborted the explicit transaction.
    pub fn is_invalidated(&self) -> bool {
        self.invalidated
    }

    /// Takes back the invalidation of a failure that changed nothing.
    pub fn restore_validity(&mut self) {
        self.invalidated = false;
        self.invalidated_message.clear();
    }

    /// The error that invalidated the open transaction, if one did.
    pub fn invalidated_message(&self) -> Option<&[u8]> {
        self.invalidated.then_some(&*self.invalidated_message)
    }

    /// The reason a transaction gives once a query failed in it (`EndQueryInternal`).
    pub const QUERY_FAILED: &[u8] = b"Failed to commit";

    /// Keeps `message` as the reason an invalidated transaction gives
    /// (`ValidChecker::Invalidate`: a later error replaces an earlier one).
    pub fn set_invalidated_message(&mut self, message: &[u8]) {
        if self.invalidated {
            self.invalidated_message = message.into();
        }
    }

    /// The transaction a statement runs in, starting one if needed. Statements that
    /// require a valid transaction check [`TransactionContext::is_invalidated`] once bound.
    pub fn current(&mut self) -> Arc<Transaction> {
        let transaction = Arc::clone(self.current.get_or_insert_with(|| Arc::new(self.manager.begin())));
        let erased: Arc<dyn std::any::Any + Send + Sync> = transaction.clone();
        self.client
            .set_active_transaction(Some(Arc::downgrade(&erased)), !self.auto_commit);
        transaction
    }

    /// The transaction a statement should run in, starting one if needed; fails if the
    /// explicit transaction was aborted.
    #[cfg(test)]
    pub fn active(&mut self) -> Result<Arc<Transaction>> {
        if self.invalidated {
            return Err(Self::aborted_error());
        }
        Ok(self.current())
    }

    /// Finishes a statement: auto-commit transactions commit on success and roll back on
    /// failure; in an explicit transaction, a failure whose error `invalidates` the
    /// transaction aborts it.
    pub fn end_statement(&mut self, success: bool, invalidates: bool) -> Result<()> {
        self.end_statement_checkpointing(success, invalidates, StatementEnd::Client, None)
    }

    /// [`TransactionContext::end_statement`] whose auto-commit runs `checkpoint` instead
    /// of logging its changes (see [`TransactionManager::commit_checkpointing`]).
    pub fn end_statement_checkpointing(
        &mut self,
        success: bool,
        invalidates: bool,
        end: StatementEnd,
        checkpoint: Option<CommitCheckpoint<'_>>,
    ) -> Result<()> {
        if self.auto_commit {
            self.invalidated = false;
            return match self.take_current() {
                Some(transaction) if success => self
                    .manager
                    .commit_checkpointing(&transaction, checkpoint)
                    .map_err(commit_error),
                Some(transaction) => {
                    self.manager.rollback(&transaction);
                    Ok(())
                }
                None => Ok(()),
            };
        }
        let (allow_invalidation, allow_rollback) = match end {
            StatementEnd::Client => (true, false),
            StatementEnd::Query { allow_invalidation } => (allow_invalidation, true),
        };
        // `ClientContext::ErrorInvalidatesTransaction`: only under
        // `SYNTACTIC_ERRORS_DO_NOT_INVALIDATE` does the kind of error decide.
        let policy_invalidates = match self.invalidation_policy {
            roastedduck_ast::TransactionInvalidationPolicy::SyntacticErrorsDoNotInvalidate => invalidates,
            roastedduck_ast::TransactionInvalidationPolicy::StandardPolicy
            | roastedduck_ast::TransactionInvalidationPolicy::AllErrorsInvalidateTransaction => true,
        };
        if !success && allow_invalidation && policy_invalidates {
            if self.auto_rollback && allow_rollback {
                self.rollback()?;
            } else {
                self.invalidated = true;
            }
        }
        Ok(())
    }

    /// `ClientContext::ApplyInvalidationPolicy` for an error outside a statement's run
    /// (a parser error): the active transaction, that of an open result included, is invalidated
    /// if the policy says so; `invalidates` is whether the error's kind invalidates transactions.
    pub fn apply_invalidation_policy(&mut self, invalidates: bool) {
        let policy_invalidates = match self.invalidation_policy {
            roastedduck_ast::TransactionInvalidationPolicy::SyntacticErrorsDoNotInvalidate => invalidates,
            roastedduck_ast::TransactionInvalidationPolicy::StandardPolicy
            | roastedduck_ast::TransactionInvalidationPolicy::AllErrorsInvalidateTransaction => true,
        };
        if policy_invalidates && (!self.auto_commit || self.current.is_some()) {
            self.invalidated = true;
        }
    }

    /// `BEGIN TRANSACTION [READ ONLY]`
    pub fn begin(&mut self, read_only: bool) -> Result<()> {
        self.begin_with_options(
            read_only,
            roastedduck_ast::TransactionInvalidationPolicy::StandardPolicy,
            false,
        )
    }

    pub fn set_invalidation_policy(&mut self, policy: roastedduck_ast::TransactionInvalidationPolicy) {
        self.invalidation_policy = policy;
    }

    pub fn begin_with_options(
        &mut self,
        read_only: bool,
        policy: roastedduck_ast::TransactionInvalidationPolicy,
        auto_rollback: bool,
    ) -> Result<()> {
        if !self.auto_commit {
            return Err(transaction_error(
                "cannot start a transaction within a transaction",
            ));
        }
        self.auto_commit = false;
        self.read_only = read_only;
        self.invalidation_policy = policy;
        self.auto_rollback = auto_rollback;
        Ok(())
    }

    /// `COMMIT`: an invalidated transaction is rolled back instead, without an error
    /// (`PhysicalTransaction` turns the COMMIT into a ROLLBACK).
    ///
    /// With `checkpoint`, the commit runs it instead of logging the changes (see
    /// [`TransactionManager::commit_checkpointing`]).
    pub fn commit(&mut self, checkpoint: Option<CommitCheckpoint<'_>>) -> Result<()> {
        if self.auto_commit {
            return Err(transaction_error("cannot commit - no transaction is active"));
        }
        self.auto_commit = true;
        let invalidated = std::mem::take(&mut self.invalidated);
        match self.take_current() {
            Some(transaction) if invalidated => {
                self.manager.rollback(&transaction);
                Ok(())
            }
            Some(transaction) => self
                .manager
                .commit_checkpointing(&transaction, checkpoint)
                .map_err(commit_error),
            None => Ok(()),
        }
    }

    /// `ROLLBACK`
    pub fn rollback(&mut self) -> Result<()> {
        if self.auto_commit {
            return Err(transaction_error("cannot rollback - no transaction is active"));
        }
        self.auto_commit = true;
        self.invalidated = false;
        if let Some(transaction) = self.take_current() {
            let external_result = transaction.rollback_participants();
            self.manager.rollback(&transaction);
            external_result?;
        }
        Ok(())
    }
}

impl Drop for TransactionContext {
    fn drop(&mut self) {
        // A connection closed mid-transaction rolls back, as in DuckDB.
        if let Some(transaction) = self.take_current() {
            self.manager.rollback(&transaction);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_transactions_follow_duckdb_rules() {
        let mut context = TransactionContext::new(Arc::default(), Arc::default());
        assert_eq!(
            context.commit(None).unwrap_err().to_string(),
            "TransactionContext Error: cannot commit - no transaction is active"
        );
        context.begin(false).unwrap();
        assert_eq!(
            context.begin(false).unwrap_err().to_string(),
            "TransactionContext Error: cannot start a transaction within a transaction"
        );
        context.active().unwrap();
        context.end_statement(false, true).unwrap();
        assert_eq!(
            context.active().unwrap_err().to_string(),
            "TransactionContext Error: Current transaction is aborted (please ROLLBACK)"
        );
        context.rollback().unwrap();
        assert!(context.is_auto_commit());
        context.active().unwrap();
        context.end_statement(true, false).unwrap();
    }
}
