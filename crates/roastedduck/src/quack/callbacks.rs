//! The SQL functions that decide who may connect to a server and what a client may run
//! (`quack_authentication_function`, `quack_authorization_function`).

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use roastedduck_common::{CaseInsensitiveMap, Error, Result};
use roastedduck_types::{LogicalTypeId, Value};

use super::settings;
use crate::database::{ClientHandle, DatabaseInstance, QueryResult, Streaming};
use crate::{Connection, Database};

/// How often closing interrupts a function that does not end.
const INTERRUPT_INTERVAL: Duration = Duration::from_millis(10);

/// Runs the functions, on connections of their own: they do not see what a client does in its
/// session.
#[derive(Debug)]
pub(super) struct Callbacks {
    instance: Weak<DatabaseInstance>,
    calls: Mutex<Calls>,
    ended: Condvar,
}

#[derive(Debug, Default)]
struct Calls {
    /// Connections for the next calls: a client that sends many small queries has one call for
    /// each.
    idle: Vec<Connection>,
    running: HashMap<u64, Arc<ClientHandle>>,
    is_closed: bool,
}

/// Takes a call off the list when it ends, however it ends: `close` waits for that.
struct RunningCall<'a> {
    callbacks: &'a Callbacks,
    id: u64,
}

impl Drop for RunningCall<'_> {
    fn drop(&mut self) {
        self.callbacks.calls().running.remove(&self.id);
        self.callbacks.ended.notify_all();
    }
}

impl Callbacks {
    pub(super) fn new(instance: Weak<DatabaseInstance>) -> Self {
        Self {
            instance,
            calls: Mutex::default(),
            ended: Condvar::new(),
        }
    }

    fn calls(&self) -> MutexGuard<'_, Calls> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Checks what a client sent as its token.
    pub(super) fn authenticate(
        &self,
        instance: &DatabaseInstance,
        connection_id: &str,
        client_token: &str,
        server_token: &str,
    ) -> Result<()> {
        let function = settings::database_text(instance, settings::AUTHENTICATION_FUNCTION)?;
        let arguments = [connection_id, client_token, server_token].map(Value::varchar);
        self.check("Authentication", &function, &arguments).map(drop)
    }

    /// Checks the text a client wants to run. The function may return another one to run in
    /// its place.
    pub(super) fn authorize(
        &self,
        instance: &DatabaseInstance,
        connection_id: &str,
        sql: &[u8],
    ) -> Result<Vec<u8>> {
        let function = settings::database_text(instance, settings::AUTHORIZATION_FUNCTION)?;
        let arguments = [
            Value::varchar(connection_id),
            Value::bytes(roastedduck_types::LogicalType::VARCHAR, sql),
        ];
        let answer = self.check("Authorization", &function, &arguments)?;
        if answer.logical_type().id() == LogicalTypeId::Varchar {
            Ok(answer.to_varchar_bytes()?.to_vec())
        } else {
            Ok(sql.to_vec())
        }
    }

    /// Fails unless the function returns something other than NULL and `false`
    /// (`AuthCallbackResult`).
    fn check(&self, what: &str, function: &str, arguments: &[Value]) -> Result<Value> {
        let answer = self.call(function, arguments).map_err(|error| {
            Error::invalid_input(roastedduck_common::byte_format!(
                "{what} callback failed: {error}",
                error = error.to_bytes()
            ))
        })?;
        if answer.is_null() || answer.as_bool() == Some(false) {
            return Err(Error::invalid_input(format!("{what} failed")));
        }
        Ok(answer)
    }

    /// `EvaluateAuthQuery`.
    fn call(&self, function: &str, arguments: &[Value]) -> Result<Value> {
        let idle = self.calls().idle.pop();
        let mut connection = match idle {
            Some(connection) => connection,
            None => Database::from_instance(&self.instance)
                .ok_or_else(closed)?
                .connect()?,
        };
        let running = self.start(&connection)?;
        let answer = evaluate(&mut connection, function, arguments);
        drop(running);
        if answer.is_ok() {
            let mut calls = self.calls();
            if !calls.is_closed {
                calls.idle.push(connection);
            }
        }
        answer
    }

    fn start(&self, connection: &Connection) -> Result<RunningCall<'_>> {
        let id = connection.connection_id();
        let mut calls = self.calls();
        if calls.is_closed {
            return Err(closed());
        }
        calls.running.insert(id, connection.client_handle());
        Ok(RunningCall { callbacks: self, id })
    }

    /// Ends the running calls and allows no more.
    pub(super) fn close(&self) {
        let mut calls = self.calls();
        calls.is_closed = true;
        let idle = std::mem::take(&mut calls.idle);
        while !calls.running.is_empty() {
            for client in calls.running.values() {
                client.interrupt();
            }
            (calls, _) = self
                .ended
                .wait_timeout(calls, INTERRUPT_INTERVAL)
                .unwrap_or_else(PoisonError::into_inner);
        }
        drop(calls);
        drop(idle);
    }
}

fn closed() -> Error {
    Error::invalid_input("Database was closed")
}

fn evaluate(connection: &mut Connection, function: &str, arguments: &[Value]) -> Result<Value> {
    let markers = vec!["?"; arguments.len()].join(", ");
    let statement = connection.prepare(format!("SELECT {function}({markers})"))?;
    let mut values = CaseInsensitiveMap::new();
    for (number, value) in (1..).zip(arguments) {
        values.insert(format!("{number}"), value.clone());
    }
    let QueryResult::Materialized(result) =
        connection.execute_prepared(&statement, &values, Streaming::Off)?
    else {
        return Err(Error::internal("a prepared statement streamed unasked"));
    };
    Ok(if result.row_count() == 0 {
        Value::null(roastedduck_types::LogicalType::SQLNULL)
    } else {
        result.value(0, 0)
    })
}
