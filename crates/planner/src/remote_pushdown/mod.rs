//! Sends statements to the attached server they are about (DuckDB 2.0.1's
//! `RemotePushdownOptimizer`).
//!
//! Before a statement is bound, a walk over its parse tree finds the catalogs it refers to.
//! If that is one catalog, with a server behind it, the statement becomes a call of the table
//! function that runs its text there. So the server uses its own indexes, statistics and
//! functions, and only the result travels. Of a statement that needs something from here as
//! well, the parts that stand for themselves are sent: an operand of a set operation, the
//! query of an `INSERT` or a `CREATE TABLE AS`.
//!
//! The walk looks up tables, functions and macros by name but knows no columns. Where it cannot
//! tell what a name means, the statement stays here.

mod expression;
pub(crate) mod strip_catalog;

use std::cell::OnceCell;
use std::sync::Arc;

use roastedduck_ast::{
    AlterInfo, AlterInfoKind, CatalogType as AstCatalogType, CreateInfo, CreateInfoKind, DropInfo,
    InsertQueryNode, OrdinalityType, ParsedExpression, ParsedExpressionKind, QualifiedName, QueryNode,
    QueryNodeKind, ResultModifier, SchemaKey, SelectStatement, SqlStatement, SqlStatementKind,
    TableFunctionRef, TableRef, TableRefKind, UpdateSetInfo,
};
use roastedduck_catalog::backend::{RemoteServer, RemoteStatement};
use roastedduck_catalog::{Catalog, CatalogType, EntryKind};
use roastedduck_common::{ByteString, CaseInsensitiveMap, Error, Result};

use self::expression::Folding;
use crate::binder::Binder;
use crate::binder::query_node::build;
use crate::context::ClientContext;

/// Rewrites `statement` if it, or a part of it, can run at an attached server.
pub(crate) fn rewrite(binder: &Binder, statement: &mut SqlStatement) -> Result<()> {
    let context = &binder.context;
    if !context.config.remote_pushdown || !context.catalogs.iter().any(|catalog| server(catalog).is_some()) {
        return Ok(());
    }
    let pushdown = RemotePushdown {
        binder,
        context,
        search_path: OnceCell::new(),
    };
    pushdown.statement(&mut statement.kind)
}

fn server(catalog: &Catalog) -> Option<&dyn RemoteServer> {
    catalog.backend().and_then(|backend| backend.server())
}

/// What a part of a statement refers to (`CatalogPushdownResult`).
#[derive(Clone)]
enum Reference {
    /// Nothing that lives in a catalog.
    Nothing,
    /// One catalog that has a server.
    Server(Arc<Catalog>),
    /// Something from here, several servers, or something unknown.
    Other,
}

impl Reference {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Nothing, reference) | (reference, Self::Nothing) => reference,
            (Self::Server(left), Self::Server(right)) if Arc::ptr_eq(&left, &right) => Self::Server(left),
            _ => Self::Other,
        }
    }
}

/// The names a part of a statement can refer to besides those in catalogs.
#[derive(Default)]
struct Names<'a> {
    parent: Option<&'a Names<'a>>,
    ctes: CaseInsensitiveMap<Reference, ByteString>,
    /// Whether a table from here is in scope. Any column may be one of it, as the columns of
    /// tables are not known yet.
    has_local_table: bool,
}

impl<'a> Names<'a> {
    fn child(&'a self) -> Self {
        Names {
            parent: Some(self),
            ctes: CaseInsensitiveMap::default(),
            has_local_table: self.has_local_table,
        }
    }

    /// The reference for a table that keeps the statement here.
    fn local_table(&mut self) -> Reference {
        self.has_local_table = true;
        Reference::Other
    }

    fn ancestors(&self) -> impl Iterator<Item = &Self> {
        std::iter::successors(Some(self), |names| names.parent)
    }

    fn cte(&self, name: &[u8]) -> Option<&Reference> {
        self.ancestors().find_map(|names| names.ctes.get(name))
    }
}

/// The catalogs a name without one can be in.
struct SearchPath {
    servers: Vec<Arc<Catalog>>,
    local: Vec<(ByteString, SchemaKey)>,
}

/// Whether the entry of a statement is there already or not.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    New,
    Existing,
}

struct RemotePushdown<'a> {
    binder: &'a Binder,
    context: &'a ClientContext,
    search_path: OnceCell<SearchPath>,
}

impl RemotePushdown<'_> {
    fn statement(&self, kind: &mut SqlStatementKind) -> Result<()> {
        let names = &mut Names::default();
        match kind {
            SqlStatementKind::Explain(explain) => return self.statement(&mut explain.statement.kind),
            SqlStatementKind::Select(select) => {
                if let Reference::Server(catalog) = self.node(names, &mut select.node)? {
                    *kind = select_from(run_query(&catalog, &mut select.node)?);
                }
            }
            SqlStatementKind::Insert(_)
            | SqlStatementKind::Update(_)
            | SqlStatementKind::Delete(_)
            | SqlStatementKind::MergeInto(_) => {
                let statement = std::mem::replace(kind, SqlStatementKind::Disconnect);
                let mut node = statement
                    .into_dml_node()
                    .ok_or_else(|| Error::internal("a statement without a query node"))?;
                *kind = match self.node(names, &mut node)? {
                    Reference::Server(catalog) => select_from(run_query(&catalog, &mut node)?),
                    _ => node
                        .into_dml_statement()
                        .ok_or_else(|| Error::internal("a query node without a statement"))?,
                };
            }
            SqlStatementKind::Create(info) => {
                if let Reference::Server(catalog) = self.create(names, info)? {
                    strip_catalog::strip_create(info, &catalog.name());
                    *kind = run_definition(&catalog, info.to_sql())?;
                }
            }
            SqlStatementKind::Drop(info) => {
                if let Reference::Server(catalog) = self.drop_target(info)? {
                    strip_catalog::strip_drop(info, &catalog.name());
                    *kind = run_definition(&catalog, info.to_sql_bytes())?;
                }
            }
            SqlStatementKind::Alter(info) => {
                if let Reference::Server(catalog) = self.alter_target(info)? {
                    strip_catalog::strip_alter(info, &catalog.name());
                    *kind = run_definition(&catalog, info.to_sql_bytes())?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn node(&self, names: &mut Names<'_>, node: &mut QueryNode) -> Result<Reference> {
        // The server gets all CTEs, those nothing refers to included.
        let mut ctes = Reference::Nothing;
        for (name, cte) in node.cte_map.map.iter_mut() {
            let mut reference = self.node(&mut names.child(), &mut cte.query_node)?;
            for key in &mut cte.key_targets {
                reference = reference.merge(self.expression(names, key)?);
            }
            ctes = ctes.merge(reference.clone());
            names.ctes.insert(name.clone(), reference);
        }
        let modifiers = &mut node.modifiers;
        let reference = match &mut node.kind {
            QueryNodeKind::Select(select) => {
                let mut reference = self.table(names, &mut select.from_table)?;
                reference = reference.merge(self.expressions(names, &mut select.select_list)?);
                reference = reference.merge(self.optional(names, &mut select.where_clause)?);
                reference = reference.merge(self.positional(names, &mut select.group_expressions)?);
                reference = reference.merge(self.optional(names, &mut select.having)?);
                reference = reference.merge(self.optional(names, &mut select.qualify)?);
                reference.merge(self.modifiers(names, modifiers)?.unwrap_or(Reference::Nothing))
            }
            QueryNodeKind::SetOperation(set_operation) => {
                self.set_operation(names, &mut set_operation.children, modifiers)?
            }
            QueryNodeKind::RecursiveCte(cte) => {
                let left = self.node(&mut names.child(), &mut cte.left)?;
                // The recursive part can read the CTE itself, which counts as its first part.
                let mut recursive = names.child();
                recursive.ctes.insert(cte.cte_name.clone(), left.clone());
                let right = self.node(&mut recursive.child(), &mut cte.right)?;
                let keys = self.expressions(names, &mut cte.key_targets)?;
                let modifiers = self.modifiers(names, modifiers)?.unwrap_or(Reference::Nothing);
                left.merge(right).merge(keys).merge(modifiers)
            }
            QueryNodeKind::Insert(insert) => self.insert(names, insert)?,
            QueryNodeKind::Delete(delete) => {
                let mut reference = self.table(names, &mut delete.table)?;
                for using in &mut delete.using_clauses {
                    reference = reference.merge(self.table(names, using)?);
                }
                reference = reference.merge(self.optional(names, &mut delete.condition)?);
                reference.merge(self.expressions(names, &mut delete.returning_list)?)
            }
            QueryNodeKind::Update(update) => {
                let mut reference = self.table(names, &mut update.table)?;
                if let Some(from) = &mut update.from_table {
                    reference = reference.merge(self.table(names, from)?);
                }
                reference = reference.merge(self.set_info(names, &mut update.set_info)?);
                reference.merge(self.expressions(names, &mut update.returning_list)?)
            }
            QueryNodeKind::Merge(merge) => {
                let mut reference = self.table(names, &mut merge.target)?;
                reference = reference.merge(self.table(names, &mut merge.source)?);
                reference = reference.merge(self.optional(names, &mut merge.join_condition)?);
                for action in merge.actions.iter_mut().flat_map(|(_, actions)| actions) {
                    reference = reference.merge(self.optional(names, &mut action.condition)?);
                    if let Some(update) = &mut action.update_info {
                        reference = reference.merge(self.set_info(names, update)?);
                    }
                    reference = reference.merge(self.expressions(names, &mut action.expressions)?);
                }
                reference.merge(self.expressions(names, &mut merge.returning_list)?)
            }
            QueryNodeKind::Copy(_) => return Ok(Reference::Other),
        };
        Ok(reference.merge(ctes))
    }

    fn set_operation(
        &self,
        names: &mut Names<'_>,
        operands: &mut [QueryNode],
        modifiers: &mut [ResultModifier],
    ) -> Result<Reference> {
        let mut reference = Reference::Nothing;
        let mut references = Vec::with_capacity(operands.len());
        for operand in operands.iter_mut() {
            let operand = self.node(&mut names.child(), operand)?;
            reference = reference.merge(operand.clone());
            references.push(operand);
        }
        // An `ORDER BY` can repeat an expression of an operand, which would no longer be found
        // in an operand that is sent away.
        let has_modifiers = match self.modifiers(names, modifiers)? {
            Some(modifiers) => {
                reference = reference.merge(modifiers);
                true
            }
            None => false,
        };
        if !matches!(reference, Reference::Server(_)) && !has_modifiers {
            for (operand, reference) in operands.iter_mut().zip(references) {
                send_part(names, operand, &reference)?;
            }
        }
        Ok(reference)
    }

    fn insert(&self, names: &mut Names<'_>, insert: &mut InsertQueryNode) -> Result<Reference> {
        let mut reference = self.base_table(&mut names.child(), &insert.qualified_name)?;
        if let Some(select) = &mut insert.select_statement {
            let rows = self.node(&mut names.child(), &mut select.node)?;
            reference = reference.merge(rows.clone());
            if !matches!(reference, Reference::Server(_)) {
                send_part(names, &mut select.node, &rows)?;
            }
        }
        if let Some(on_conflict) = &mut insert.on_conflict_info {
            reference = reference.merge(self.optional(names, &mut on_conflict.condition)?);
            if let Some(set_info) = &mut on_conflict.set_info {
                reference = reference.merge(self.set_info(names, set_info)?);
            }
        }
        Ok(reference.merge(self.expressions(names, &mut insert.returning_list)?))
    }

    fn set_info(&self, names: &Names<'_>, set_info: &mut UpdateSetInfo) -> Result<Reference> {
        let condition = self.optional(names, &mut set_info.condition)?;
        Ok(condition.merge(self.expressions(names, &mut set_info.expressions)?))
    }

    /// The reference of the expressions in `modifiers`, if there are any.
    fn modifiers(&self, names: &Names<'_>, modifiers: &mut [ResultModifier]) -> Result<Option<Reference>> {
        let mut result = None;
        let mut add = |reference| {
            result = Some(result.take().unwrap_or(Reference::Nothing).merge(reference));
        };
        for modifier in modifiers {
            match modifier {
                ResultModifier::Order(order) => {
                    for order in &mut order.orders {
                        add(self.expression_in(names, &mut order.expression, Folding::Children)?);
                    }
                }
                ResultModifier::Limit(limit) => {
                    for count in [&mut limit.limit, &mut limit.offset].into_iter().flatten() {
                        add(self.expression(names, count)?);
                    }
                }
                ResultModifier::Distinct(distinct) => {
                    for target in &mut distinct.distinct_on_targets {
                        add(self.expression_in(names, target, Folding::Children)?);
                    }
                }
            }
        }
        Ok(result)
    }

    fn table(&self, names: &mut Names<'_>, table: &mut TableRef) -> Result<Reference> {
        match &mut table.kind {
            TableRefKind::BaseTable(base) => self.base_table(names, &base.qualified_name),
            TableRefKind::Join(join) => {
                let left = self.table(names, &mut join.left)?;
                // The right side can refer to the left one.
                let right = self.table(&mut names.child(), &mut join.right)?;
                Ok(left
                    .merge(right)
                    .merge(self.optional(names, &mut join.condition)?))
            }
            TableRefKind::Subquery(subquery) => {
                let reference = self.node(&mut names.child(), &mut subquery.subquery.node)?;
                if matches!(reference, Reference::Other) {
                    names.has_local_table = true;
                }
                Ok(reference)
            }
            TableRefKind::ExpressionList(list) => {
                let mut reference = Reference::Nothing;
                for row in &mut list.values {
                    reference = reference.merge(self.expressions(names, row)?);
                }
                Ok(reference)
            }
            TableRefKind::TableFunction(function) => self.table_function(names, function),
            TableRefKind::Empty | TableRefKind::ColumnData(_) => Ok(Reference::Nothing),
            TableRefKind::Pivot(_) | TableRefKind::Show(_) => Ok(Reference::Other),
        }
    }

    fn base_table(&self, names: &mut Names<'_>, name: &QualifiedName) -> Result<Reference> {
        let (catalog, schema) = self.resolve(name)?;
        let table = name.name();
        if catalog.is_empty()
            && schema.is_empty()
            && let Some(reference) = names.cte(table).cloned()
        {
            return Ok(match reference {
                Reference::Other => names.local_table(),
                reference => reference,
            });
        }
        let server = if !catalog.is_empty() {
            self.server_catalog(&catalog)
        } else if self.is_local(CatalogType::Table, &schema, table)? {
            None
        } else {
            self.only_server()
        };
        // For a table that is missing, the binder has a better message than the server.
        match server {
            Some(server) if self.exists(&server.name(), &schema, CatalogType::Table, table)? => {
                Ok(Reference::Server(server))
            }
            _ => Ok(names.local_table()),
        }
    }

    fn table_function(&self, names: &mut Names<'_>, function: &mut TableFunctionRef) -> Result<Reference> {
        let ParsedExpressionKind::Function(call) = &mut function.function.kind else {
            return Err(Error::internal("a table function that is not a function"));
        };
        let mut reference = self.function_owner(&call.qualified_name)?;
        if matches!(reference, Reference::Other) {
            return Ok(names.local_table());
        }
        for argument in call.children_mut() {
            // The alias of an argument is the name of a parameter, but a folded expression gets
            // one that says what it was.
            let is_named = !argument.alias.is_empty();
            reference = reference.merge(self.expression(names, argument)?);
            if !is_named {
                argument.alias.clear();
            }
        }
        Ok(reference)
    }

    /// Where a table function runs: at a server, or anywhere if it computes its rows from
    /// its arguments alone.
    fn function_owner(&self, name: &QualifiedName) -> Result<Reference> {
        let (catalog, schema) = self.resolve(name)?;
        let function = name.name();
        let server = if catalog.is_empty() {
            let path = self.search_path();
            for (catalog, path_schema) in &path.local {
                let schema = if schema.is_empty() { path_schema } else { &schema };
                let entry =
                    self.context
                        .get_entry(catalog, schema, CatalogType::TableFunction, function, true)?;
                if let Some(entry) = entry
                    && let EntryKind::TableFunction(set) = &entry.entry.kind
                {
                    let set_returning = set.functions.iter().any(|function| function.set_returning);
                    return Ok(if set_returning {
                        Reference::Nothing
                    } else {
                        Reference::Other
                    });
                }
            }
            self.only_server()
        } else {
            self.server_catalog(&catalog)
        };
        Ok(server
            .filter(|catalog| server_runs(catalog, function))
            .map_or(Reference::Other, Reference::Server))
    }

    fn create(&self, names: &Names<'_>, info: &mut CreateInfo) -> Result<Reference> {
        let target = match &info.kind {
            CreateInfoKind::Secret(_) | CreateInfoKind::Trigger(_) => return Ok(Reference::Other),
            _ if info.temporary => Reference::Other,
            CreateInfoKind::Schema(_) => {
                // The path of a new schema starts with a catalog if it has several parts.
                let catalog = if info.catalog.is_empty() {
                    ByteString::new()
                } else {
                    self.context.resolve_qualification(&info.catalog, &info.schema).0
                };
                self.definition_target(&catalog, &SchemaKey::default(), Target::New, None, b"")?
            }
            _ => {
                let (catalog, schema) = self.resolve_parts(&info.catalog, &info.schema)?;
                self.definition_target(&catalog, &schema, Target::New, None, b"")?
            }
        };
        let CreateInfoKind::Table(table) = &mut info.kind else {
            return Ok(target);
        };
        let Some(query) = &mut table.query else {
            return Ok(target);
        };
        // The query runs once, so it matters where. Everything else a definition says belongs to
        // the catalog of the new entry, whatever it names.
        let rows = self.node(&mut names.child(), &mut query.node)?;
        let reference = target.merge(rows.clone());
        if !matches!(reference, Reference::Server(_)) {
            send_part(names, &mut query.node, &rows)?;
        }
        Ok(reference)
    }

    fn drop_target(&self, info: &DropInfo) -> Result<Reference> {
        let Some(kind) = definable(info.catalog_type) else {
            return Ok(Reference::Other);
        };
        let (catalog, schema) = if info.qualified_name.path.is_empty() {
            self.resolve_parts(&info.catalog, &info.schema)?
        } else {
            self.resolve(&info.qualified_name)?
        };
        self.definition_target(&catalog, &schema, Target::Existing, Some(kind), &info.name)
    }

    fn alter_target(&self, info: &AlterInfo) -> Result<Reference> {
        let kind = match &info.kind {
            // A comment on a column can be about a table or a view: both are found as tables.
            AlterInfoKind::AlterTable(_) | AlterInfoKind::SetColumnComment(_) => Some(CatalogType::Table),
            AlterInfoKind::AlterView(_) => Some(CatalogType::View),
            AlterInfoKind::ChangeOwnership(change) => CatalogType::from_ast(change.entry_catalog_type),
            AlterInfoKind::SetComment(comment) => CatalogType::from_ast(comment.entry_catalog_type),
            // The name of an attached database is known here only.
            AlterInfoKind::AlterDatabase(_) | AlterInfoKind::AlterSchema(_) => None,
        };
        let Some(kind) = kind else {
            return Ok(Reference::Other);
        };
        let (catalog, schema) = self.resolve_parts(&info.catalog, &info.schema)?;
        self.definition_target(&catalog, &schema, Target::Existing, Some(kind), &info.name)
    }

    /// Where the entry of a definition lives (`ResolveDDLTarget`).
    fn definition_target(
        &self,
        catalog: &ByteString,
        schema: &SchemaKey,
        target: Target,
        kind: Option<CatalogType>,
        name: &[u8],
    ) -> Result<Reference> {
        let server = if !catalog.is_empty() {
            self.server_catalog(catalog)
        } else if target == Target::New {
            // Where the binder would create it.
            let default = if schema.is_empty() {
                self.context.default_catalog()
            } else {
                self.context.default_catalog_for(schema)
            };
            self.only_server()
                .filter(|server| server.name().eq_ignore_ascii_case(&default))
        } else {
            match kind {
                // A schema is not found through the search path.
                None | Some(CatalogType::Schema) => None,
                Some(kind) if self.is_local(kind, schema, name)? => None,
                Some(_) => self.only_server(),
            }
        };
        Ok(server.map_or(Reference::Other, Reference::Server))
    }

    /// The catalog of a name, if it says one, and the schema.
    fn resolve(&self, name: &QualifiedName) -> Result<(ByteString, SchemaKey)> {
        self.resolve_parts(name.catalog(), &name.schema_key())
    }

    fn resolve_parts(&self, catalog: &ByteString, schema: &SchemaKey) -> Result<(ByteString, SchemaKey)> {
        let (catalog, schema) = self.context.bind_schema_or_catalog(catalog, schema)?;
        Ok(self.context.resolve_qualification(&catalog, &schema))
    }

    fn server_catalog(&self, name: &[u8]) -> Option<Arc<Catalog>> {
        self.context
            .catalog(name)
            .filter(|catalog| server(catalog).is_some())
            .cloned()
    }

    fn search_path(&self) -> &SearchPath {
        self.search_path.get_or_init(|| {
            let mut path = SearchPath {
                servers: Vec::new(),
                local: Vec::new(),
            };
            for (name, schema) in self.context.full_search_path() {
                let Some(catalog) = self.context.catalog(&name) else {
                    continue;
                };
                if server(catalog).is_none() {
                    path.local.push((name, schema));
                } else if !path.servers.iter().any(|known| Arc::ptr_eq(known, catalog)) {
                    path.servers.push(Arc::clone(catalog));
                }
            }
            path
        })
    }

    /// The server of the search path, if there is exactly one.
    fn only_server(&self) -> Option<Arc<Catalog>> {
        match self.search_path().servers.as_slice() {
            [server] => Some(Arc::clone(server)),
            _ => None,
        }
    }

    /// Whether a catalog of the search path that is not a server's has the entry.
    fn is_local(&self, kind: CatalogType, schema: &SchemaKey, name: &[u8]) -> Result<bool> {
        for (catalog, path_schema) in &self.search_path().local {
            let schema = if schema.is_empty() { path_schema } else { schema };
            if self.exists(catalog, schema, kind, name)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn exists(&self, catalog: &[u8], schema: &SchemaKey, kind: CatalogType, name: &[u8]) -> Result<bool> {
        let main = SchemaKey::main();
        let schema = if schema.is_empty() { &main } else { schema };
        let entry = self.context.get_entry(catalog, schema, kind, name, true)?;
        Ok(entry.is_some())
    }
}

/// The kinds of entries that a server can have.
fn definable(kind: AstCatalogType) -> Option<CatalogType> {
    use AstCatalogType::{
        IndexEntry, MacroEntry, SchemaEntry, SequenceEntry, TableEntry, TableMacroEntry, TypeEntry, ViewEntry,
    };
    match kind {
        TableEntry | ViewEntry | SchemaEntry | IndexEntry | SequenceEntry | TypeEntry | MacroEntry
        | TableMacroEntry => CatalogType::from_ast(kind),
        _ => None,
    }
}

fn server_runs(catalog: &Catalog, function: &[u8]) -> bool {
    server(catalog).is_some_and(|server| server.runs_table_function(function))
}

/// The table that is the result of `sql` at the server of `catalog`.
fn run(catalog: &Catalog, sql: ByteString, statement: RemoteStatement) -> Result<TableRef> {
    let server = server(catalog).ok_or_else(|| Error::internal("a catalog without a server"))?;
    Ok(build::table_ref(TableRefKind::TableFunction(TableFunctionRef {
        function: Box::new(server.execute(sql, statement)?),
        column_name_alias: Vec::new(),
        with_ordinality: OrdinalityType::WithoutOrdinality,
    })))
}

/// The query that runs `sql` at the server of `catalog` as it is written, for a client that is
/// connected to it (`Catalog::RemoteExecute(string)` in `ClientContext::SubmitStatement`).
pub fn run_as_written(catalog: &Catalog, sql: ByteString) -> Result<SqlStatementKind> {
    Ok(select_from(run(catalog, sql, RemoteStatement::Verbatim)?))
}

/// Whether a client can connect to `catalog` (`RemoteCapability::CONNECT`).
pub fn can_connect(catalog: &Catalog) -> bool {
    server(catalog).is_some()
}

fn run_query(catalog: &Catalog, node: &mut QueryNode) -> Result<TableRef> {
    strip_catalog::strip_query(node, &catalog.name());
    run(catalog, node.to_sql_bytes(), RemoteStatement::Query)
}

fn run_definition(catalog: &Catalog, sql: Option<ByteString>) -> Result<SqlStatementKind> {
    let sql = sql.ok_or_else(|| Error::internal("a definition without SQL"))?;
    Ok(select_from(run(catalog, sql, RemoteStatement::Definition)?))
}

/// Sends `node`, a part of a statement that stays here, if `reference` is a server.
fn send_part(names: &Names<'_>, node: &mut QueryNode, reference: &Reference) -> Result<()> {
    let Reference::Server(catalog) = reference else {
        return Ok(());
    };
    // The part may read a CTE that is defined around it, which the server would not know.
    let has_ctes = names
        .ancestors()
        .flat_map(|names| names.ctes.iter())
        .any(|(_, cte)| !matches!(cte, Reference::Other));
    if !has_ctes {
        *node = select_all(run_query(catalog, node)?);
    }
    Ok(())
}

/// `SELECT * FROM table`.
fn select_all(table: TableRef) -> QueryNode {
    let mut select = build::select_node();
    select.select_list.push(ParsedExpression::star());
    select.from_table = Box::new(table);
    build::query_node(QueryNodeKind::Select(Box::new(select)))
}

fn select_from(table: TableRef) -> SqlStatementKind {
    SqlStatementKind::Select(SelectStatement {
        node: Box::new(select_all(table)),
        named_param_map: CaseInsensitiveMap::default(),
    })
}
