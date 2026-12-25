//! `CONNECT` and `DISCONNECT`: a connection whose statements another database runs
//! (`PhysicalConnect`, `PhysicalDisconnect` and the check in `ClientContext::SubmitStatement`).

use std::sync::{Arc, Weak};

use roastedduck_ast::{
    AttachInfo, ConnectInfo, DetachInfo, OnCreateConflict, OnEntryNotFound, SqlStatement, SqlStatementKind,
};
use roastedduck_common::{ByteString, CaseInsensitiveMap, Error, Result, byte_format};
use roastedduck_planner::remote_pushdown;
use roastedduck_types::Value;

use super::{AttachPurpose, Connection};
use crate::attached::AttachedDatabase;

/// `CONNECTED_PARAMETERS_ERROR`
const PARAMETERS: &str = "Parameterized prepared statements cannot be executed while CONNECT-ed; DISCONNECT first, \
                          or run the SQL as a fresh statement to route through the CONNECT binding";

/// The database a connection is connected to.
#[derive(Debug)]
pub(super) struct ConnectedDatabase {
    /// `None` after it was detached. The connection must not run its next statement here as if
    /// nothing had happened, so it stays connected until `DISCONNECT`.
    database: Weak<AttachedDatabase>,
    /// Whether `CONNECT` attached the database itself, under a name nobody knows
    /// (`AttachOptions::ephemeral`).
    is_ephemeral: bool,
}

fn quoted(name: &[u8]) -> ByteString {
    roastedduck_types::identifier::write_quoted_bytes(name, b'"')
}

impl Connection {
    /// Whether another database runs the statements (`ClientContext::IsConnected`).
    pub fn is_connected(&self) -> bool {
        self.remote.is_some()
    }

    /// The connected database, unless it was detached (`TryGetConnectedCatalog`).
    fn connected_database(&self) -> Option<Arc<AttachedDatabase>> {
        let database = self.remote.as_ref()?.database.upgrade()?;
        self.database
            .instance
            .databases
            .is_attached(&database)
            .then_some(database)
    }

    /// What a prompt shows for the connected database: its name, or where it is if it has none
    /// (`connect_name_prefix`), or where it is (`connect_display_prefix`).
    pub fn connected_to(&self, by_name: bool) -> Option<ByteString> {
        let database = self.connected_database()?;
        let is_ephemeral = self.remote.as_ref().is_some_and(|remote| remote.is_ephemeral);
        if by_name && !is_ephemeral {
            return Some((&*database.name()).into());
        }
        let server = database.catalog.backend().and_then(|backend| backend.server());
        server.map(roastedduck_catalog::backend::RemoteServer::display_name)
    }

    /// `CONNECT`
    pub(super) fn run_connect(&mut self, target: &ConnectInfo) -> Result<()> {
        if target.target_is_local {
            return Err(Error::not_implemented("CONNECT LOCAL is not yet implemented"));
        }
        if target.external_resource.is_none() && target.name.is_empty() {
            return Err(Error::not_implemented(
                "CONNECT with no target is not yet implemented",
            ));
        }
        if self.is_connected() {
            let current = self.connected_database();
            return Err(Error::invalid_input(byte_format!(
                "Already connected to \"{}\"; DISCONNECT first before issuing another CONNECT",
                current.map_or_else(
                    || "<detached>".into(),
                    |current| ByteString::from(&*current.name())
                )
            )));
        }
        if target.name_is_string_literal || target.external_resource.is_some() {
            return self.connect_to_address(target);
        }
        let database = self
            .database
            .instance
            .databases
            .get(&target.name)
            .ok_or_else(|| {
                Error::invalid_input(byte_format!("Database {} is not attached", quoted(&target.name)))
            })?;
        if !remote_pushdown::can_connect(&database.catalog) {
            return Err(Error::invalid_input(byte_format!(
                "Database {} does not support CONNECT",
                quoted(&database.name())
            )));
        }
        self.remote = Some(ConnectedDatabase {
            database: Arc::downgrade(&database),
            is_ephemeral: false,
        });
        Ok(())
    }

    /// `CONNECT '<address>'` and `CONNECT TO EXTERNAL RESOURCE`: attaches the database for as
    /// long as the connection lasts.
    fn connect_to_address(&mut self, target: &ConnectInfo) -> Result<()> {
        let name = byte_format!("__connect_{}", roastedduck_parser::build::random_uuid());
        let options = target.options.iter();
        let mut info = AttachInfo {
            name: name.clone(),
            path: target.name.clone(),
            options: options
                .map(|(key, value)| (ByteString::from(key.as_str()), value.clone()))
                .collect(),
            on_conflict: OnCreateConflict::ErrorOnConflict,
            parsed_options: CaseInsensitiveMap::default(),
            parsed_path: None,
            external_resource: target.external_resource.clone(),
        };
        info.options.insert("hidden".into(), Value::boolean(true));
        self.run_attach(&info, AttachPurpose::Connect)?;
        let database = self
            .database
            .instance
            .databases
            .get(&name)
            .ok_or_else(|| Error::internal("CONNECT did not attach its database"))?;
        if remote_pushdown::can_connect(&database.catalog) {
            self.remote = Some(ConnectedDatabase {
                database: Arc::downgrade(&database),
                is_ephemeral: true,
            });
            return Ok(());
        }
        // An in-memory database has no path, only the name it was attached by.
        let path = Some(database.path.clone())
            .filter(|path| !path.is_empty())
            .unwrap_or_else(|| target.name.clone());
        drop(database);
        self.detach_ephemeral(name)?;
        Err(if target.external_resource.is_some() {
            Error::invalid_input(
                "CONNECT TO EXTERNAL RESOURCE: the provisioned resource does not support CONNECT",
            )
        } else {
            Error::invalid_input(byte_format!(
                "CONNECT '{path}': the attached database does not support CONNECT"
            ))
        })
    }

    fn detach_ephemeral(&mut self, name: ByteString) -> Result<()> {
        self.detach(&DetachInfo {
            name,
            if_not_found: OnEntryNotFound::ReturnNull,
        })
    }

    /// `DISCONNECT`
    pub(super) fn run_disconnect(&mut self) -> Result<()> {
        let database = self.connected_database();
        let Some(remote) = self.remote.take() else {
            return Err(Error::invalid_input(
                "DISCONNECT: no active CONNECT (already on LOCAL)",
            ));
        };
        match database {
            Some(database) if remote.is_ephemeral => {
                let name = (&*database.name()).into();
                drop(database);
                self.detach_ephemeral(name)
            }
            _ => Ok(()),
        }
    }

    /// The statement to run for `statement`: while connected, the query that has the connected
    /// database run its text. `CONNECT` and `DISCONNECT` are always for this connection.
    pub(super) fn route_statement(&mut self, statement: SqlStatement) -> Result<SqlStatement> {
        if !self.is_connected()
            || matches!(
                statement.kind,
                SqlStatementKind::Connect(_) | SqlStatementKind::Disconnect
            )
        {
            return Ok(statement);
        }
        if !statement.named_param_map.is_empty() {
            return Err(connected_parameters_error());
        }
        let Some(database) = self.connected_database() else {
            return Err(Error::invalid_input(
                "The connected database has been detached out from under this connection. Issue DISCONNECT to \
                 clear the connection before running further SQL.",
            ));
        };
        let kind = remote_pushdown::run_as_written(&database.catalog, statement.query.clone())?;
        // It shares the transaction this connection has at the connected database, if any.
        self.outside_local_transaction = !self.transactions.has_current()
            || !self.transactions.current().has_participant(&database.name());
        Ok(SqlStatement {
            query: statement.query,
            location: statement.location,
            length: statement.length,
            ..SqlStatement::new(kind)
        })
    }
}

pub(super) fn connected_parameters_error() -> Error {
    Error::invalid_input(PARAMETERS)
}
