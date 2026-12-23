//! A table or view of the server (`postgres_table_entry.cpp`).
use roastedduck_catalog::Transaction;
use roastedduck_catalog::backend::{BackendScan, TableBackend, TableMutation};
use roastedduck_common::{Error, Result};
use roastedduck_function::FunctionClient;
use roastedduck_postgres::types::{Annotation, PostgresType, scalar_oid};
use roastedduck_types::{LogicalType, LogicalTypeId};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Weak};

use super::PgCatalog;
use crate::postgres::copy::CopyFormat;
use crate::postgres::settings::{self, QueryMode};
use crate::postgres::{identifier, mutation, scan};

/// What a column gets if an INSERT has no value for it (`PostgresColumnDefault`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::postgres) enum ColumnDefault {
    /// NULL.
    None,
    /// A default expression, a sequence or an identity: the server fills it in for a NULL.
    Value,
    /// The server computes it from other columns.
    Generated,
}

#[derive(Clone, Debug)]
pub(in crate::postgres) struct PgColumn {
    /// The name at the server, where other columns can have the same name in another case.
    pub name: String,
    pub logical_type: LogicalType,
    pub postgres: PostgresType,
    /// The type at the server as SQL names it, if the server has told it.
    pub type_name: Option<String>,
    pub default: ColumnDefault,
}

impl PgColumn {
    /// The type of the column at the server, if the server does not assign a value of the type that
    /// DuckDB reads the column as: a string to a JSONB, a UUID or an enum, or an array of them.
    ///
    /// Read values into a column of this type. A cast to it would cut off text that is too long for a
    /// domain over `varchar(n)`, where an assignment is an error.
    pub fn server_type(&self) -> Option<&str> {
        let reads_other = self.postgres.annotation != Annotation::Standard
            || self
                .logical_type
                .contains_type(|ty| matches!(ty.id(), LogicalTypeId::Enum | LogicalTypeId::Struct))
            || (self.logical_type.id() == LogicalTypeId::Varchar && !self.is_text())
            || self.has_other_elements();
        self.type_name.as_deref().filter(|_| reads_other)
    }

    /// Whether the column is an array of a type that DuckDB reads as another, such as JSONB.
    pub fn has_other_elements(&self) -> bool {
        fn element(ty: &PostgresType) -> &PostgresType {
            ty.children.first().map_or(ty, element)
        }
        self.logical_type.id() == LogicalTypeId::List
            && element(&self.postgres).annotation != Annotation::Standard
    }

    /// Whether the server compares the column as the string that DuckDB reads.
    pub fn is_text(&self) -> bool {
        match &self.type_name {
            Some(name) => {
                let name = name.strip_prefix("\"pg_catalog\".").unwrap_or(name);
                ["\"text\"", "\"varchar\"", "\"bpchar\""].contains(&name)
            }
            None => self.logical_type == LogicalType::VARCHAR,
        }
    }
}

#[derive(Debug)]
pub(in crate::postgres) struct PgTable {
    pub catalog: Weak<PgCatalog>,
    pub schema: String,
    pub name: String,
    pub columns: Vec<PgColumn>,
    /// About how many pages the table has at the server.
    pub pages: Arc<AtomicI64>,
}

impl PgTable {
    pub fn catalog(&self) -> Result<Arc<PgCatalog>> {
        self.catalog
            .upgrade()
            .ok_or_else(|| Error::internal("Postgres catalog has closed"))
    }

    pub fn page_count(&self) -> i64 {
        self.pages.load(Ordering::Acquire)
    }

    pub fn relation(&self) -> String {
        format!("{}.{}", identifier(&self.schema), identifier(&self.name))
    }

    /// The format in which rows are sent to the table (`GetCopyFormat`).
    pub fn copy_format(&self, client: &FunctionClient) -> Result<CopyFormat> {
        let text = match QueryMode::of(client)? {
            QueryMode::PlainQueryText => true,
            QueryMode::CopyBinary | QueryMode::PlainQueryBinary => false,
            QueryMode::Auto => !settings::flag(client, "pg_use_binary_copy", true),
        };
        let needs_text = |column: &PgColumn| requires_text(&column.logical_type, &column.postgres);
        if text || self.columns.iter().any(needs_text) {
            Ok(CopyFormat::Text)
        } else {
            Ok(CopyFormat::Binary)
        }
    }
}

/// Whether the server's binary form of a type is not the plain one of the DuckDB type.
fn requires_text(ty: &LogicalType, postgres: &PostgresType) -> bool {
    if postgres.annotation != Annotation::Standard {
        return true;
    }
    match ty.id() {
        LogicalTypeId::List => {
            let (Some(child), Some(child_type)) = (ty.child_type(), postgres.children.first()) else {
                return true;
            };
            let other_element =
                child.id() != LogicalTypeId::List && scalar_oid(child) != Some(child_type.oid);
            other_element || requires_text(child, child_type)
        }
        LogicalTypeId::Struct => {
            let fields = ty.struct_children().unwrap_or_default();
            fields.len() != postgres.children.len()
                || fields
                    .iter()
                    .zip(&postgres.children)
                    .any(|((_, field), field_type)| {
                        scalar_oid(field).is_none() || requires_text(field, field_type)
                    })
        }
        _ => false,
    }
}

impl TableBackend for PgTable {
    /// Begins the transaction at the server, as DuckDB does.
    fn has_storage_info(&self, client: &Arc<FunctionClient>, transaction: &Transaction) -> Result<bool> {
        self.catalog()?.transaction(client, transaction)?.connection()?;
        Ok(true)
    }
    fn validate_insert(&self, returning: bool) -> Result<()> {
        if returning {
            return Err(Error::binder(
                "RETURNING clause not yet supported for insertion into Postgres table",
            ));
        }
        Ok(())
    }
    fn validate_update(&self, returning: bool, _defaults: bool) -> Result<()> {
        if returning {
            return Err(Error::binder(
                "RETURNING clause not yet supported for updates of a Postgres table",
            ));
        }
        Ok(())
    }
    fn validate_delete(&self, returning: bool) -> Result<()> {
        if returning {
            return Err(Error::binder(
                "RETURNING clause not yet supported for deletion of a Postgres table",
            ));
        }
        Ok(())
    }
    fn validate_merge(&self, returning: bool) -> Result<()> {
        if returning {
            return Err(Error::not_implemented(
                "RETURNING is not implemented for Postgres yet",
            ));
        }
        Ok(())
    }
    fn begin_insert(
        &self,
        client: &Arc<FunctionClient>,
        transaction: &Transaction,
    ) -> Result<Box<dyn TableMutation>> {
        let catalog = self.catalog()?;
        catalog.mark_write(transaction)?;
        let pg = catalog.transaction(client, transaction)?;
        if catalog.reads_text(client)? {
            Ok(Box::new(mutation::PlainInsert::new(pg, self)))
        } else {
            Ok(Box::new(mutation::CopyInsert::new(pg, self)?))
        }
    }
    fn begin_update(
        &self,
        client: &Arc<FunctionClient>,
        transaction: &Transaction,
        columns: &[usize],
        defaults: &[bool],
    ) -> Result<Box<dyn TableMutation>> {
        let catalog = self.catalog()?;
        catalog.mark_write(transaction)?;
        let pg = catalog.transaction(client, transaction)?;
        let columns = columns
            .iter()
            .map(|index| self.columns.get(*index))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| Error::internal("Invalid Postgres updated column"))?;
        Ok(Box::new(mutation::Update::new(pg, self, &columns, defaults)?))
    }
    fn begin_delete(
        &self,
        client: &Arc<FunctionClient>,
        transaction: &Transaction,
        row_id: usize,
    ) -> Result<Box<dyn TableMutation>> {
        let catalog = self.catalog()?;
        catalog.mark_write(transaction)?;
        let pg = catalog.transaction(client, transaction)?;
        Ok(Box::new(mutation::Delete::new(pg, self, row_id)))
    }
    fn scan(&self, client: &Arc<FunctionClient>, transaction: &Transaction) -> Result<BackendScan> {
        let catalog = self.catalog()?;
        // The transaction at the server begins with the first statement about the database.
        catalog.transaction(client, transaction)?;
        scan::table(&catalog, client, self)
    }
}
