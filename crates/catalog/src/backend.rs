//! Internal adapters for engine-owned catalogs and tables with non-native storage.
//! These Rust traits are not an extension loading ABI or a public plugin protocol.
use std::any::Any;
use std::sync::Arc;

use roastedduck_ast::SchemaKey;
use roastedduck_common::{ByteString, Result};
use roastedduck_function::{FunctionClient, FunctionData, TableFunction};

use crate::{CatalogEntry, CatalogType, Transaction};

/// Metadata lookup may perform I/O and must preserve provider errors. In particular,
/// an authentication or connection failure is not a missing catalog entry.
#[doc(hidden)]
pub trait CatalogBackend: std::fmt::Debug + Send + Sync {
    fn catalog_type(&self) -> &str;
    fn default_schema(&self) -> &[u8];
    /// Enumerate provider metadata without populating native catalog sets. The schemas in the
    /// empty schema are the top-level ones; a provider whose schemas do not nest has none in
    /// any other.
    fn scan(
        &self,
        _client: &Arc<FunctionClient>,
        _transaction: &Transaction,
        _kind: CatalogType,
        _schema: &SchemaKey,
    ) -> Result<Vec<Arc<CatalogEntry>>> {
        Ok(Vec::new())
    }
    /// The entry `name` of `schema`, which is empty for a top-level schema.
    fn lookup(
        &self,
        client: &Arc<FunctionClient>,
        transaction: &Transaction,
        kind: CatalogType,
        schema: &SchemaKey,
        name: &[u8],
    ) -> Result<Option<Arc<CatalogEntry>>>;
    fn create(
        &self,
        _client: &Arc<FunctionClient>,
        _transaction: &Transaction,
        _info: &roastedduck_ast::CreateInfo,
    ) -> Result<Option<Arc<CatalogEntry>>> {
        Err(roastedduck_common::Error::not_implemented(
            "CREATE is not implemented for this catalog",
        ))
    }
    /// How many bytes the provider stores (`Catalog::GetDatabaseSize`), or `None` if the
    /// catalog is not a database of its own.
    fn database_size(&self, _client: &Arc<FunctionClient>) -> Result<Option<u64>> {
        Ok(None)
    }
    /// The server behind the catalog, if it runs statements itself.
    fn server(&self) -> Option<&dyn RemoteServer> {
        None
    }
    /// The provider's own operator for a CREATE TABLE AS, as [`TableBackend::insert_plan`].
    fn create_table_as_plan(
        &self,
        _info: &roastedduck_ast::CreateInfo,
    ) -> Result<Option<Box<dyn Any + Send + Sync>>> {
        Ok(None)
    }
    /// The type in which the provider stores a column of the type `ty`: rows are cast to it.
    fn stored_type(&self, ty: &roastedduck_types::LogicalType) -> roastedduck_types::LogicalType {
        ty.clone()
    }
    fn drop_entry(
        &self,
        _client: &Arc<FunctionClient>,
        _transaction: &Transaction,
        _info: &roastedduck_ast::DropInfo,
    ) -> Result<()> {
        Err(roastedduck_common::Error::not_implemented(
            "DROP is not implemented for this catalog",
        ))
    }
    fn alter(
        &self,
        _client: &Arc<FunctionClient>,
        _transaction: &Transaction,
        _info: &roastedduck_ast::AlterInfo,
    ) -> Result<()> {
        Err(roastedduck_common::Error::not_implemented(
            "ALTER is not implemented for this catalog",
        ))
    }
}

/// A server that runs SQL for its clients (DuckDB's `RemoteCapability` and
/// `Catalog::RemoteExecute`).
#[doc(hidden)]
pub trait RemoteServer: Send + Sync {
    /// The server as a prompt shows it (`GetConnectDisplay`).
    fn display_name(&self) -> ByteString;
    /// The call of a table function that runs `sql` as the user of a connected session wrote
    /// it, `BEGIN` and `COMMIT` included.
    fn execute_text(&self, sql: ByteString) -> Result<roastedduck_ast::ParsedExpression>;
    /// How statements of DuckDB's SQL run at the server, if they can.
    fn pushdown(&self) -> Option<&dyn RemotePushdown> {
        None
    }
}

/// A part of a statement that a server may not know (`Catalog::SupportsPushdown`).
#[derive(Clone, Copy, Debug)]
#[doc(hidden)]
pub enum RemotePart<'a> {
    Expression(&'a roastedduck_ast::ParsedExpression),
    Table(&'a roastedduck_ast::TableRef),
    Query(&'a roastedduck_ast::QueryNode),
    /// A change of the catalog.
    Definition(&'a roastedduck_ast::SqlStatementKind),
}

/// Runs statements, or parts of them, at a server. Their parts are asked for one by one, each
/// after those it consists of. The names in what is run do not say the catalog.
#[doc(hidden)]
pub trait RemotePushdown: Send + Sync {
    /// `None` if the server can run `part`, else what to log should `part` turn out to be the
    /// reason why something does not run there. `context` is the planner's `Arc<ClientContext>`.
    fn refusal(&self, context: &dyn Any, part: RemotePart<'_>) -> Option<String>;
    fn log_refusal(&self, _refusal: &str) {}
    /// The table with the result of a query or of a change of rows.
    fn execute_query(
        &self,
        context: &dyn Any,
        node: roastedduck_ast::QueryNode,
    ) -> Result<roastedduck_ast::TableRef>;
    /// The table with the result of a change of the catalog.
    fn execute_definition(
        &self,
        context: &dyn Any,
        statement: roastedduck_ast::SqlStatementKind,
    ) -> Result<roastedduck_ast::TableRef>;
}

/// A real table entry can bind a provider scan while keeping its table identity
/// for dependencies and DML. Its rows are never copied into a native DataTable.
#[doc(hidden)]
pub trait TableBackend: Any + std::fmt::Debug + Send + Sync {
    fn scan(&self, client: &Arc<FunctionClient>, transaction: &Transaction) -> Result<BackendScan>;
    /// Whether the provider describes how the table is stored (`GetStorageInfo`): a size for
    /// `duckdb_tables()` and the unique indexes that `ON CONFLICT` can refer to.
    fn has_storage_info(&self, _client: &Arc<FunctionClient>, _transaction: &Transaction) -> Result<bool> {
        Ok(true)
    }
    fn validate_insert(&self, returning: bool) -> Result<()> {
        if returning {
            Err(roastedduck_common::Error::not_implemented(
                "RETURNING is not implemented for this table",
            ))
        } else {
            Ok(())
        }
    }
    fn validate_update(&self, _returning: bool, _defaults: bool) -> Result<()> {
        Err(roastedduck_common::Error::not_implemented(
            "UPDATE is not implemented for this table",
        ))
    }
    fn validate_delete(&self, _returning: bool) -> Result<()> {
        Err(roastedduck_common::Error::not_implemented(
            "DELETE is not implemented for this table",
        ))
    }
    fn validate_merge(&self, _returning: bool) -> Result<()> {
        Err(roastedduck_common::Error::not_implemented(
            "MERGE is not implemented for this table",
        ))
    }
    /// The provider's own operator for an INSERT: a `RemoteInsertPlan` of the executor, which
    /// this crate does not know. Without one the rows go through [`TableMutation`].
    fn insert_plan(&self) -> Option<Box<dyn Any + Send + Sync>> {
        None
    }
    /// Starts an INSERT of rows with a value for each column of the table.
    fn begin_insert(
        &self,
        _client: &Arc<FunctionClient>,
        _transaction: &Transaction,
    ) -> Result<Box<dyn TableMutation>> {
        Err(roastedduck_common::Error::not_implemented(
            "INSERT is not implemented for this table",
        ))
    }
    /// Starts an UPDATE. The rows have a value for each of the `columns`; those marked in
    /// `defaults` are to get their default instead.
    fn begin_update(
        &self,
        _client: &Arc<FunctionClient>,
        _transaction: &Transaction,
        _columns: &[usize],
        _defaults: &[bool],
    ) -> Result<Box<dyn TableMutation>> {
        Err(roastedduck_common::Error::not_implemented(
            "UPDATE is not implemented for this table",
        ))
    }
    fn begin_delete(
        &self,
        _client: &Arc<FunctionClient>,
        _transaction: &Transaction,
        _row_id: usize,
    ) -> Result<Box<dyn TableMutation>> {
        Err(roastedduck_common::Error::not_implemented(
            "DELETE is not implemented for this table",
        ))
    }
}

/// State of one remote mutation, including chunk boundaries and deferred work.
#[doc(hidden)]
pub trait TableMutation: std::fmt::Debug + Send {
    fn sink(&mut self, chunk: &roastedduck_types::DataChunk) -> Result<()>;
    fn finish(&mut self) -> Result<u64>;
}

#[derive(Clone, Debug)]
#[doc(hidden)]
pub struct BackendScan {
    pub function: TableFunction,
    pub bind_data: Option<Arc<dyn FunctionData>>,
    /// Virtual columns supplied by the provider, including its row identity.
    pub virtual_columns: Vec<(u64, ByteString, roastedduck_types::LogicalType)>,
}
