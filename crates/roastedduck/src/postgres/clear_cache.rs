//! `postgres_clear_cache()` (`postgres_clear_cache.cpp`).
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::{FunctionData, TableFunction, TableFunctionBindOutput};
use roastedduck_types::LogicalType;
use std::any::Any;
use std::sync::{Arc, Weak};

use crate::database::DatabaseInstance;

#[derive(Debug)]
struct ClearCache(Weak<DatabaseInstance>);

impl FunctionData for ClearCache {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Forgets what is known of the catalogs of all attached Postgres databases.
pub(crate) fn clear(instance: &DatabaseInstance) {
    for (_, catalog) in instance.databases.postgres() {
        catalog.clear_cache();
    }
}

/// Plans a statement, once more if a column was not found: what is known of the tables of a
/// server may be out of date (`PostgresExtensionState::OnPlanningError`).
pub(crate) fn plan<S: Clone, T>(
    instance: &DatabaseInstance,
    statement: S,
    plan: impl Fn(S) -> Result<T>,
) -> Result<T> {
    if instance.databases.postgres().is_empty() {
        return plan(statement);
    }
    match plan(statement.clone()) {
        Err(error) if error.kind() == ErrorKind::Binder && error.subtype() == Some("COLUMN_NOT_FOUND") => {
            clear(instance);
            plan(statement)
        }
        planned => planned,
    }
}

pub(super) fn function() -> TableFunction {
    TableFunction::new("postgres_clear_cache", Vec::new())
        .with_bind(|input| {
            let context = super::context(input)?;
            let instance = crate::database::instance_state(context)?.instance();
            Ok(TableFunctionBindOutput {
                return_types: vec![LogicalType::BOOLEAN],
                names: vec!["Success".into()],
                bind_data: Some(Arc::new(ClearCache(instance))),
            })
        })
        .with_scan(|data, _, state, output| {
            output.set_len(0);
            if state.position == 0 {
                state.position = 1;
                let ClearCache(instance) = data
                    .and_then(|data| data.as_any().downcast_ref())
                    .ok_or_else(|| Error::internal("postgres_clear_cache without bind data"))?;
                if let Some(instance) = instance.upgrade() {
                    clear(&instance);
                }
            }
            Result::Ok(false)
        })
}
