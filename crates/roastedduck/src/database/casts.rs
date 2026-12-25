//! The casts of a database as a connection binds them.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

use roastedduck_function::FunctionClient;
use roastedduck_function::cast::CastFunctionSet;

use crate::Database;

/// The casts of a connection for any thread, also while another one uses the connection. It
/// keeps the database open.
#[derive(Debug)]
pub struct ConnectionCasts {
    database: Database,
    client: Arc<FunctionClient>,
    /// The casts bound for the connection, with the set they were made from.
    bound: Mutex<Option<(Arc<CastFunctionSet>, Arc<CastFunctionSet>)>>,
}

impl ConnectionCasts {
    pub(super) fn new(database: Database, client: Arc<FunctionClient>) -> Self {
        Self {
            database,
            client,
            bound: Mutex::default(),
        }
    }

    /// `CastFunctionSet::Get(context)` with the context in `BindCastInput`: when extension casts
    /// read the connection's settings, they are bound for it.
    pub fn get(&self) -> Arc<CastFunctionSet> {
        let instance = self.database.instance();
        let casts = instance.casts();
        if !instance.client_casts.load(Ordering::Acquire) {
            return casts;
        }
        let mut bound = self.bound.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((base, bound)) = bound.as_ref()
            && Arc::ptr_eq(base, &casts)
        {
            return Arc::clone(bound);
        }
        let client_casts = Arc::new(casts.with_client(Arc::clone(&self.client)));
        *bound = Some((casts, Arc::clone(&client_casts)));
        client_casts
    }
}
