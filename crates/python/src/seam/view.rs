//! Views over Python objects.

use super::inline::{SourceInliner, select_all};
use super::names;
use crate::engine::sources::SourceRegistry;
use roastedduck::{Connection, SqlStatement};
use roastedduck_ast::{
    CreateInfoKind, ExternalDependency, QualifiedName, QueryNodeKind, SchemaKey, SelectStatement,
    SqlStatementKind, TableRef,
};
use roastedduck_catalog::{CatalogEntry, CatalogType, EntryKind};
use roastedduck_common::{Error, Result};
use roastedduck_parser::build;
use roastedduck_planner::ClientContext;
use std::any::Any;
use std::sync::Arc;

/// Marks a view `register()` made, which `register()` may replace and `unregister()` drops.
const REGISTER_TAG: &str = "duckdb_python_register";

pub struct ViewRequest<'a> {
    pub name: &'a QualifiedName,
    pub sql: &'a str,
    pub temporary: bool,
    pub replace: bool,
    pub registered: bool,
}

/// The view `register()` made under this name.
fn registered_view(context: &ClientContext, name: &[u8]) -> Result<Option<Arc<CatalogEntry>>> {
    let found = context.get_named_entry(b"temp", &SchemaKey::main(), CatalogType::View, name, true)?;
    Ok(found
        .map(|found| found.entry)
        .filter(|entry| matches!(entry.kind, EntryKind::View(_)) && entry.tags.get(REGISTER_TAG).is_some()))
}

pub fn is_registered(context: &ClientContext, name: &[u8]) -> Result<bool> {
    Ok(registered_view(context, name)?.is_some())
}

/// What a view `register()` made under this name reads, which is its source's own table.
pub fn registered_source(context: &ClientContext, name: &[u8]) -> Result<Option<TableRef>> {
    let Some(view) = registered_view(context, name)? else {
        return Ok(None);
    };
    Ok(match &view.kind {
        EntryKind::View(view) => match &view.query.node.kind {
            QueryNodeKind::Select(select) => Some((*select.from_table).clone()),
            _ => None,
        },
        _ => None,
    })
}

/// Whether a view of this name would be written to a file, which cannot hold a Python object.
fn is_stored_in_a_file(context: &ClientContext, name: &QualifiedName) -> Result<bool> {
    let (mut catalog, schema) = context.bind_schema_or_catalog(name.catalog(), &name.schema_key())?;
    if catalog.is_empty() {
        catalog = if schema.is_empty() {
            context.default_catalog()
        } else {
            context.default_catalog_for(&schema)
        };
    }
    Ok(context
        .catalog(&catalog)
        .is_some_and(|catalog| catalog.storage_version().is_some() || catalog.backend().is_some()))
}

/// The single SELECT in a text.
pub fn parse_select(connection: &mut Connection, sql: &str) -> Result<SelectStatement> {
    let mut statements = connection.parse_query(sql.as_bytes())?;
    let count = statements.len();
    match statements.pop() {
        Some(SqlStatement {
            kind: SqlStatementKind::Select(select),
            ..
        }) if count == 1 => Ok(select),
        // A PIVOT whose values come from the data parses into several statements, which no view
        // can hold.
        Some(statement) if count == 1 => Err(Error::invalid_input(format!(
            "Expected exactly one SELECT statement, found a {} statement",
            crate::connection::type_name(statement.statement_type()).to_uppercase()
        ))),
        _ => Err(Error::invalid_input(format!(
            "Expected exactly one SELECT statement, found {count} statements"
        ))),
    }
}

/// The `CREATE VIEW` for a request, with the sources it reads inside its query. `sources` are kept
/// alive by the view itself.
pub fn statement(
    connection: &mut Connection,
    registry: &SourceRegistry,
    request: &ViewRequest<'_>,
    sources: Option<Arc<dyn Any + Send + Sync>>,
) -> Result<SqlStatement> {
    let mut query = parse_select(connection, request.sql)?;
    let quoted = names::quoted(request.name);
    // An error inside would abort the caller's transaction, so the refusals come after.
    let (refused_rows, refused_object) = connection.run_in_transaction(true, |context| {
        let mut inliner = SourceInliner::new(context, registry);
        inliner.run(&mut query)?;
        let stored =
            !request.temporary && inliner.reads_process && is_stored_in_a_file(context, request.name)?;
        Ok((!request.temporary && inliner.reads_rows, stored))
    })?;
    if refused_rows {
        return Err(Error::invalid_input(format!(
            "Cannot create the view {quoted}: it reads rows held in this process, which a view cannot store. Use rel.create(name) to store them in a table, or con.register(name, rel) for a temporary view for the life of the connection."
        )));
    }
    if refused_object {
        return Err(Error::invalid_input(format!(
            "Cannot create the view {quoted}: it reads a Python object, which lives only in this process and cannot be stored in a database file. Use register() for a view that reads it in this session."
        )));
    }
    if let Some(sources) = sources {
        // The view reads its query through a subquery that holds the sources: every copy the
        // engine makes of the reference, for a bind or a rename, keeps them.
        let mut subquery = build::subquery_ref(query);
        subquery.external_dependency = ExternalDependency::new(Arc::new(sources));
        query = select_all(subquery);
    }
    // The engine's own parse of the CREATE VIEW, so that the name is read as SQL reads it.
    let head = format!(
        "CREATE {}{}VIEW {quoted} AS SELECT 1",
        if request.replace { "OR REPLACE " } else { "" },
        if request.temporary { "TEMPORARY " } else { "" },
    );
    let mut statement = connection
        .parse_query(head.as_bytes())?
        .pop()
        .ok_or_else(|| Error::internal("No CREATE VIEW statement"))?;
    if let SqlStatementKind::Create(info) = &mut statement.kind {
        if let CreateInfoKind::View(view) = &mut info.kind {
            *view.query = query;
        }
        if request.registered {
            info.tags.insert(REGISTER_TAG, "true".to_owned());
        }
    }
    Ok(statement)
}
