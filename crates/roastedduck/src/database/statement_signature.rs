//! What a client asks about a statement without running it (DuckDB's
//! `ClientContext::BindStatement`), and the client work that needs a transaction
//! (`ClientContext::RunFunctionInTransaction`).

use std::sync::Arc;

use roastedduck_ast::SqlStatement;
use roastedduck_common::{ByteString, Error, ErrorKind, Result};
use roastedduck_planner::{
    ClientContext, PlannedStatement, Planner, StatementProperties, StatementReturnType,
};
use roastedduck_types::LogicalType;

use super::prepared_statement::{EXPANDING_PARAMETERS_ERROR, bound_values};
use super::{ParameterValues, collect_modified_databases};
use crate::Connection;
use crate::transaction::TransactionContext;

/// A parameter of a statement that was bound without values.
#[derive(Clone, Debug)]
pub struct StatementParameter {
    pub identifier: ByteString,
    pub index: u64,
    /// `UNKNOWN` if nothing in the statement gives the parameter a type.
    pub ty: LogicalType,
}

/// The columns and properties of a bound statement (DuckDB's `StatementSignature`).
#[derive(Clone, Debug, Default)]
pub struct StatementSignature {
    pub names: Vec<ByteString>,
    pub types: Vec<LogicalType>,
    /// In the order of the statement's parameter map; empty if it was bound with values.
    pub parameters: Vec<StatementParameter>,
    pub properties: StatementProperties,
    /// Whether the statement writes to a database (`!StatementProperties::IsReadOnly`).
    pub writes: bool,
    /// Whether the statement expands into several, so that only running it tells its columns.
    pub metadata_deferred: bool,
}

/// `Exception::InvalidatesDatabase`.
const fn invalidates_database(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::Fatal)
}

impl Connection {
    /// Runs `work` in the current transaction, or in one of its own outside any
    /// (`ClientContext::RunFunctionInTransaction`): its error aborts an explicit transaction
    /// as a statement's does. An open result stays open.
    pub fn run_in_transaction<T>(
        &mut self,
        requires_valid_transaction: bool,
        work: impl FnOnce(&Arc<ClientContext>) -> Result<T>,
    ) -> Result<T> {
        if requires_valid_transaction && self.transactions.is_invalidated() {
            return Err(TransactionContext::aborted_error());
        }
        let owns_transaction = !self.transactions.has_current();
        self.function_client.set_settings(self.settings_snapshot());
        let transaction = self.transactions.current();
        let context = self.client_context(transaction);
        let outcome = self.in_query_scope(|_| work(&context));
        drop(context);
        let invalidates = outcome
            .as_ref()
            .is_err_and(|error| super::invalidates_transaction(error.kind()));
        let ended = if owns_transaction || !self.transactions.is_auto_commit() {
            self.end_client_statement(outcome.is_ok(), invalidates)
        } else {
            Ok(())
        };
        outcome.and_then(|value| ended.map(|()| value))
    }

    /// The type a client names. Looking a name up changes nothing, so an error leaves the
    /// transaction as it was.
    pub fn parse_type_name(&mut self, name: &[u8]) -> Result<LogicalType> {
        self.run_in_transaction(true, |context| {
            match roastedduck_csv::read_csv::transform_bytes_to_logical_type(context, name) {
                Err(error) if invalidates_database(error.kind()) => Err(error),
                parsed => Ok(parsed),
            }
        })?
    }

    /// Binds `statement` without running it (`ClientContext::BindStatement`). Binding changes
    /// nothing, so an error leaves the caller's transaction as it was.
    pub fn bind_statement(&mut self, statement: SqlStatement) -> Result<StatementSignature> {
        self.bind_signature(statement, None)
    }

    /// [`Connection::bind_statement`] with values for the parameters, so that the names and
    /// types are those of the statement that runs with them.
    pub fn bind_statement_with(
        &mut self,
        statement: SqlStatement,
        values: &ParameterValues,
    ) -> Result<StatementSignature> {
        self.bind_signature(statement, Some(values))
    }

    fn bind_signature(
        &mut self,
        statement: SqlStatement,
        values: Option<&ParameterValues>,
    ) -> Result<StatementSignature> {
        let has_parameters = !statement.named_param_map.is_empty();
        let mut expanded = self.expand_leaving_transaction(statement)?;
        let statement = match (expanded.pop(), expanded.is_empty()) {
            (None, _) => {
                return Ok(StatementSignature {
                    properties: StatementProperties {
                        return_type: StatementReturnType::Nothing,
                        ..StatementProperties::default()
                    },
                    ..StatementSignature::default()
                });
            }
            (Some(_), false) if has_parameters || values.is_some() => {
                return Err(Error::invalid_input(EXPANDING_PARAMETERS_ERROR));
            }
            (Some(_), false) => {
                return Ok(StatementSignature {
                    names: vec!["unknown".into()],
                    types: vec![LogicalType::UNKNOWN],
                    metadata_deferred: true,
                    ..StatementSignature::default()
                });
            }
            (Some(statement), true) => statement,
        };
        let depth = statement.depth;
        let parameters = statement.named_param_map.clone();
        let bound = self.on_statement_stack(depth, super::RunMode::MATERIALIZE, |connection, _| {
            connection.run_in_transaction(false, |context| {
                let planner = Planner::new(Arc::clone(context));
                let planned =
                    planner.create_plan_with_values(statement, values.map(bound_values).unwrap_or_default());
                match planned {
                    Err(error) if invalidates_database(error.kind()) => Err(error),
                    planned => Ok(planned),
                }
            })
        })?;
        let PlannedStatement {
            plan,
            names,
            types,
            properties,
            parameters: resolved,
            ..
        } = bound?;
        let mut modified = properties.modified_databases.clone();
        if let Some(plan) = &plan {
            collect_modified_databases(
                plan,
                self.database.instance(),
                &self.used_databases,
                &self.default_catalog(),
                &mut modified,
            );
        }
        let parameters = if values.is_some() {
            Vec::new()
        } else {
            parameters
                .iter_keys()
                .map(|(identifier, &index)| StatementParameter {
                    identifier: identifier.clone(),
                    index,
                    ty: resolved.get(identifier).map_or(LogicalType::UNKNOWN, |data| {
                        data.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .return_type
                            .clone()
                    }),
                })
                .collect()
        };
        Ok(StatementSignature {
            names,
            types,
            parameters,
            properties,
            writes: !modified.is_empty(),
            metadata_deferred: false,
        })
    }

    /// The statements `statement` stands for. An error leaves an explicit transaction valid.
    fn expand_leaving_transaction(&mut self, statement: SqlStatement) -> Result<Vec<SqlStatement>> {
        let was_invalidated = self.transactions.is_invalidated();
        self.expand_statement(statement).inspect_err(|error| {
            if !was_invalidated && !invalidates_database(error.kind()) {
                self.transactions.restore_validity();
            }
        })
    }
}
