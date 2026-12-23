//! Prepared statements (DuckDB's `PreparedStatementData`, `StatementProperties`,
//! `BoundParameterMap`).

use std::sync::{Arc, Mutex, PoisonError};

use roastedduck_ast::{SqlStatement, StatementType};
use roastedduck_common::{CaseInsensitiveMap, Error, Result};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

use crate::expression::{
    BoundParameterData, BoundParameterExpression, Expression, ExpressionKind, SharedParameterData,
};
use crate::kept_binds::{KeptBind, KeptBinds};

/// What kind of result a statement returns (DuckDB's `StatementReturnType`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StatementReturnType {
    /// A query result with rows.
    #[default]
    QueryResult,
    /// The number of changed rows.
    ChangedRows,
    /// Nothing.
    Nothing,
}

/// Properties of a bound statement (DuckDB's `StatementProperties`).
// Mirrors DuckDB's `StatementProperties` field for field, flags included.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug)]
pub struct StatementProperties {
    /// Whether the statement must run inside a valid (not aborted) transaction.
    pub requires_valid_transaction: bool,
    /// Whether every parameter's type could be resolved.
    pub bound_all_parameters: bool,
    /// Whether re-executing requires binding again (volatile catalog state, ...).
    pub always_require_rebind: bool,
    pub return_type: StatementReturnType,
    /// The number of prepared statement parameters.
    pub parameter_count: usize,
    /// The databases that functions in the statement write to, in the order their
    /// calls were bound (`RegisterDBModify` by a function's `get_modified_databases`).
    pub modified_databases: Vec<roastedduck_common::ByteString>,
    /// Whether the statement reads an entry of a database: a table, a view, a sequence or a
    /// macro the user made (a `read_databases` that is not empty).
    pub reads_database: bool,
}

impl StatementProperties {
    /// Checks the number of supplied values (DuckDB's `CheckParameterCount`).
    pub fn check_parameter_count(&self, count: usize) -> Result<()> {
        let required = self.parameter_count;
        if count != required {
            return Err(Error::binder(format!(
                "Parameter/argument count mismatch for prepared statement. Expected {required}, got {count}"
            )));
        }
        Ok(())
    }
}

impl Default for StatementProperties {
    fn default() -> Self {
        Self {
            requires_valid_transaction: true,
            bound_all_parameters: true,
            always_require_rebind: false,
            return_type: StatementReturnType::QueryResult,
            parameter_count: 0,
            modified_databases: Vec::new(),
            reads_database: false,
        }
    }
}

/// A statement prepared with `PREPARE` (DuckDB's `PreparedStatementData`).
#[derive(Clone, Debug)]
pub struct PreparedStatementData {
    /// Default used by the bound comparisons in a reusable prepared plan.
    pub default_collation: Option<String>,
    pub statement_type: StatementType,
    /// The statement as parsed, bound again for each execution.
    pub unbound_statement: SqlStatement,
    pub names: Vec<roastedduck_common::ByteString>,
    pub types: Vec<LogicalType>,
    pub properties: StatementProperties,
    /// The parameters and their resolved types.
    pub value_map: CaseInsensitiveMap<SharedParameterData, roastedduck_common::ByteString>,
    /// Bound plan awaiting physical-preparation metadata checks. Consumed when the
    /// client prepares it; execution still binds against current catalog state.
    pub preparation_plan: Option<crate::LogicalOperator>,
    /// What binding the statement already ran.
    pub kept_binds: Vec<KeptBind>,
}

impl PreparedStatementData {
    /// Rust rebuilds the plan at execution to see current catalog entries.
    /// Preserve the comparisons bound at PREPARE without changing the
    /// session default for other statements.
    pub fn binding_context(&self, mut context: Arc<crate::ClientContext>) -> Arc<crate::ClientContext> {
        if let Some(collation) = &self.default_collation
            && context.config.default_collation != *collation
        {
            Arc::make_mut(&mut context)
                .config
                .default_collation
                .clone_from(collation);
        }
        context
    }

    /// `PreparedStatementData::RequireRebind`, but for changes in the catalog: whether DuckDB
    /// binds the statement again to run it with `values`, as constants, or runs the plan it
    /// prepared.
    pub fn requires_rebind(
        &self,
        values: &CaseInsensitiveMap<BoundParameterData, roastedduck_common::ByteString>,
    ) -> bool {
        self.properties.always_require_rebind
            || !self.properties.bound_all_parameters
            || values
                .iter()
                .any(|(name, data)| self.parameter_type(name).as_ref() != Some(data.value.logical_type()))
    }

    /// Checks the number of supplied values (DuckDB's `CheckParameterCount`).
    pub fn check_parameter_count(&self, count: usize) -> Result<()> {
        self.properties.check_parameter_count(count)
    }

    /// The type a parameter was resolved to, if any.
    pub fn parameter_type(&self, identifier: impl AsRef<[u8]>) -> Option<LogicalType> {
        self.value_map.get(identifier).map(|data| {
            data.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .return_type
                .clone()
        })
    }
}

/// The parameters of the statement being bound (DuckDB's `BoundParameterMap`).
#[derive(Debug, Default)]
pub struct BoundParameterMap {
    /// Values supplied up front (`EXECUTE` with values): bound as constants.
    pub parameter_data: CaseInsensitiveMap<BoundParameterData, roastedduck_common::ByteString>,
    /// The parameters bound so far.
    pub parameters: CaseInsensitiveMap<SharedParameterData, roastedduck_common::ByteString>,
    /// Whether the statement must be bound again once all types are known.
    pub rebind: bool,
    /// Whether DuckDB would run the plan it prepared with these values, where they are
    /// parameters and not constants ([`PreparedStatementData::requires_rebind`]).
    pub reuses_plan: bool,
    pub(crate) kept_binds: KeptBinds,
}

impl BoundParameterMap {
    pub fn new(
        parameter_data: CaseInsensitiveMap<BoundParameterData, roastedduck_common::ByteString>,
    ) -> Self {
        Self {
            parameter_data,
            parameters: CaseInsensitiveMap::default(),
            rebind: false,
            reuses_plan: false,
            kept_binds: KeptBinds::default(),
        }
    }

    /// The type of a supplied parameter value, or `UNKNOWN`.
    pub fn return_type(&self, identifier: impl AsRef<[u8]>) -> LogicalType {
        self.parameter_data
            .get(identifier)
            .map_or(LogicalType::UNKNOWN, |data| data.return_type.clone())
    }

    /// A parameter expression sharing data with every other occurrence of `identifier`
    /// (DuckDB's `BindParameterExpression`).
    pub fn bind_parameter_expression(
        &mut self,
        identifier: impl AsRef<[u8]>,
        alias: impl AsRef<[u8]>,
    ) -> Expression {
        let identifier = identifier.as_ref();
        let identifier_type = self.return_type(identifier);
        let data = if let Some(data) = self.parameters.get(identifier) {
            Arc::clone(data)
        } else {
            let data = Arc::new(Mutex::new(BoundParameterData {
                value: Value::default(),
                return_type: identifier_type.clone(),
            }));
            self.parameters.insert(identifier, Arc::clone(&data));
            data
        };
        let param_type = data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .return_type
            .clone();
        if identifier_type.id() == LogicalTypeId::Unknown && param_type.id() != LogicalTypeId::Unknown {
            self.rebind = true;
        }
        let mut expression = Expression::new(
            roastedduck_ast::ExpressionType::ValueParameter,
            identifier_type,
            ExpressionKind::Parameter(BoundParameterExpression {
                identifier: identifier.into(),
                parameter_data: data,
            }),
        );
        expression.alias = alias.as_ref().into();
        expression
    }
}
