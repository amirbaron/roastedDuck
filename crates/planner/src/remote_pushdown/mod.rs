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
//! tell what a name means, the statement stays here. It also does if the server says that it
//! does not know a part of it ([`RemotePushdown::refusal`]).

mod expression;
mod local;
pub(crate) mod strip_catalog;

pub use local::{BoundQuery, bind_new_table, bind_query};

use std::cell::OnceCell;
use std::sync::Arc;

use roastedduck_ast::{
    AlterInfo, AlterInfoKind, CatalogType as AstCatalogType, CreateInfo, CreateInfoKind, DropInfo,
    OrdinalityType, ParsedExpression, ParsedExpressionKind, QualifiedName, QueryNode, QueryNodeKind,
    ResultModifier, SchemaKey, SelectStatement, SqlStatement, SqlStatementKind, TableFunctionRef, TableRef,
    TableRefKind, UpdateSetInfo, build,
};
use roastedduck_catalog::backend::{RemotePart, RemotePushdown, RemoteServer};
use roastedduck_catalog::{Catalog, CatalogType, EntryKind};
use roastedduck_common::{ByteString, CaseInsensitiveMap, Error, Result};

use self::expression::Folding;
use crate::binder::Binder;
use crate::context::ClientContext;

/// Rewrites `statement` if it, or a part of it, can run at an attached server.
pub(crate) fn rewrite(binder: &Binder, statement: &mut SqlStatement) -> Result<()> {
    let context = &binder.context;
    if !context.config.remote_pushdown {
        return Ok(());
    }
    let servers: Vec<_> = context
        .catalogs
        .iter()
        .filter(|catalog| pushdown(catalog).is_some())
        .cloned()
        .collect();
    if servers.is_empty() {
        return Ok(());
    }
    let optimizer = Optimizer {
        binder,
        context,
        servers,
        search_path: OnceCell::new(),
    };
    optimizer.statement(&mut statement.kind)
}

fn server(catalog: &Catalog) -> Option<&dyn RemoteServer> {
    catalog.backend().and_then(|backend| backend.server())
}

fn pushdown(catalog: &Catalog) -> Option<&dyn RemotePushdown> {
    server(catalog).and_then(RemoteServer::pushdown)
}

/// What a part of a statement refers to (`CatalogPushdownResult`).
#[derive(Clone)]
enum Reference {
    /// Nothing that lives in a catalog. It can run at any server but those that refuse a part
    /// of it.
    Nothing(Vec<Refusal>),
    /// One catalog that has a server.
    Server(Arc<Catalog>),
    /// Something from here, several servers, or something unknown.
    Other,
}

/// What a server said of a part that it does not know.
#[derive(Clone)]
struct Refusal {
    server: Arc<Catalog>,
    note: String,
}

impl Reference {
    const NOTHING: Self = Self::Nothing(Vec::new());

    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Nothing(mut left), Self::Nothing(right)) => {
                for refusal in right {
                    if !left
                        .iter()
                        .any(|known| Arc::ptr_eq(&known.server, &refusal.server))
                    {
                        left.push(refusal);
                    }
                }
                Self::Nothing(left)
            }
            (Self::Nothing(refusals), Self::Server(catalog))
            | (Self::Server(catalog), Self::Nothing(refusals)) => {
                match refusals
                    .iter()
                    .find(|refusal| Arc::ptr_eq(&refusal.server, &catalog))
                {
                    Some(refusal) => refused(&catalog, &refusal.note),
                    None => Self::Server(catalog),
                }
            }
            (Self::Server(left), Self::Server(right)) if Arc::ptr_eq(&left, &right) => Self::Server(left),
            _ => Self::Other,
        }
    }
}

/// The reference of a part that would run at the server of `catalog` if that knew it.
fn refused(catalog: &Catalog, note: &str) -> Reference {
    if let Some(pushdown) = pushdown(catalog) {
        pushdown.log_refusal(note);
    }
    Reference::Other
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

struct Optimizer<'a> {
    binder: &'a Binder,
    context: &'a ClientContext,
    /// The catalogs whose servers run parts of statements.
    servers: Vec<Arc<Catalog>>,
    search_path: OnceCell<SearchPath>,
}

impl Optimizer<'_> {
    fn statement(&self, kind: &mut SqlStatementKind) -> Result<()> {
        let names = &mut Names::default();
        match kind {
            SqlStatementKind::Explain(explain) => return self.statement(&mut explain.statement.kind),
            SqlStatementKind::Select(select) => {
                if let Reference::Server(catalog) = self.node(names, &mut select.node)? {
                    *kind = select_from(self.run_query(&catalog, &mut select.node)?);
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
                    Reference::Server(catalog) => select_from(self.run_query(&catalog, &mut node)?),
                    _ => node
                        .into_dml_statement()
                        .ok_or_else(|| Error::internal("a query node without a statement"))?,
                };
            }
            SqlStatementKind::Create(_) | SqlStatementKind::Drop(_) | SqlStatementKind::Alter(_) => {
                if let Reference::Server(catalog) = self.definition(names, kind)? {
                    let definition = std::mem::replace(kind, SqlStatementKind::Disconnect);
                    *kind = select_from(self.run_definition(&catalog, definition)?);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// The reference of `part`, whose own parts have the reference `reference`: asks the
    /// servers where it could run whether they know it.
    fn judge(&self, reference: Reference, part: RemotePart<'_>) -> Reference {
        let context = &self.binder.context;
        let refusal =
            |catalog: &Catalog| pushdown(catalog).and_then(|pushdown| pushdown.refusal(context, part));
        match reference {
            Reference::Server(catalog) => match refusal(&catalog) {
                Some(note) => refused(&catalog, &note),
                None => Reference::Server(catalog),
            },
            Reference::Nothing(mut refusals) => {
                for server in &self.servers {
                    if !refusals.iter().any(|known| Arc::ptr_eq(&known.server, server))
                        && let Some(note) = refusal(server)
                    {
                        let server = server.clone();
                        refusals.push(Refusal { server, note });
                    }
                }
                Reference::Nothing(refusals)
            }
            Reference::Other => Reference::Other,
        }
    }

    fn node(&self, names: &mut Names<'_>, node: &mut QueryNode) -> Result<Reference> {
        // The server gets all CTEs, those nothing refers to included.
        let mut ctes = Reference::NOTHING;
        for (name, cte) in node.cte_map.map.iter_mut() {
            let mut reference = self.node(&mut names.child(), &mut cte.query_node)?;
            for key in &mut cte.key_targets {
                reference = reference.merge(self.expression(names, key)?);
            }
            ctes = ctes.merge(reference.clone());
            names.ctes.insert(name.clone(), reference);
        }
        if matches!(node.kind, QueryNodeKind::Insert(_)) {
            let reference = self.insert(names, node)?.merge(ctes);
            return Ok(self.judge(reference, RemotePart::Query(node)));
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
                reference.merge(self.modifiers(names, modifiers)?.unwrap_or(Reference::NOTHING))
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
                let modifiers = self.modifiers(names, modifiers)?.unwrap_or(Reference::NOTHING);
                left.merge(right).merge(keys).merge(modifiers)
            }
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
            QueryNodeKind::Insert(_) | QueryNodeKind::Copy(_) => return Ok(Reference::Other),
        };
        Ok(self.judge(reference.merge(ctes), RemotePart::Query(node)))
    }

    fn set_operation(
        &self,
        names: &mut Names<'_>,
        operands: &mut [QueryNode],
        modifiers: &mut [ResultModifier],
    ) -> Result<Reference> {
        let mut reference = Reference::NOTHING;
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
                self.send_part(names, operand, &reference)?;
            }
        }
        Ok(reference)
    }

    fn insert(&self, names: &mut Names<'_>, node: &mut QueryNode) -> Result<Reference> {
        let QueryNodeKind::Insert(insert) = &mut node.kind else {
            return Err(Error::internal("an INSERT that is none"));
        };
        let mut reference = self.base_table(&mut names.child(), &insert.qualified_name)?;
        let rows = match &mut insert.select_statement {
            Some(select) => self.node(&mut names.child(), &mut select.node)?,
            None => Reference::NOTHING,
        };
        reference = reference.merge(rows.clone());
        // The rows alone can come from a server that does not run the INSERT.
        if matches!(rows, Reference::Server(_))
            && !matches!(
                self.judge(reference.clone(), RemotePart::Query(node)),
                Reference::Server(_)
            )
            && let QueryNodeKind::Insert(insert) = &mut node.kind
            && let Some(select) = &mut insert.select_statement
        {
            self.send_part(names, &mut select.node, &rows)?;
        }
        let QueryNodeKind::Insert(insert) = &mut node.kind else {
            return Err(Error::internal("an INSERT that is none"));
        };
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
            result = Some(result.take().unwrap_or(Reference::NOTHING).merge(reference));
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
        let reference = self.table_parts(names, table)?;
        let is_remote = matches!(reference, Reference::Server(_));
        let reference = self.judge(reference, RemotePart::Table(table));
        if is_remote
            && matches!(reference, Reference::Other)
            && matches!(
                table.kind,
                TableRefKind::BaseTable(_) | TableRefKind::TableFunction(_) | TableRefKind::Subquery(_)
            )
        {
            names.has_local_table = true;
        }
        Ok(reference)
    }

    fn table_parts(&self, names: &mut Names<'_>, table: &mut TableRef) -> Result<Reference> {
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
                let mut reference = Reference::NOTHING;
                for row in &mut list.values {
                    reference = reference.merge(self.expressions(names, row)?);
                }
                Ok(reference)
            }
            TableRefKind::TableFunction(_) => self.table_function(names, table),
            TableRefKind::Empty | TableRefKind::ColumnData(_) => Ok(Reference::NOTHING),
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

    fn table_function(&self, names: &mut Names<'_>, table: &mut TableRef) -> Result<Reference> {
        let mut reference = self.function_owner(table)?;
        if matches!(reference, Reference::Other) {
            return Ok(names.local_table());
        }
        let TableRefKind::TableFunction(function) = &mut table.kind else {
            return Err(Error::internal("a table function that is none"));
        };
        let ParsedExpressionKind::Function(call) = &mut function.function.kind else {
            return Err(Error::internal("a table function that is not a function"));
        };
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
    fn function_owner(&self, table: &TableRef) -> Result<Reference> {
        let TableRefKind::TableFunction(function) = &table.kind else {
            return Err(Error::internal("a table function that is none"));
        };
        let ParsedExpressionKind::Function(call) = &function.function.kind else {
            return Err(Error::internal("a table function that is not a function"));
        };
        let (catalog, schema) = self.resolve(&call.qualified_name)?;
        let function = call.function_name();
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
                        Reference::NOTHING
                    } else {
                        Reference::Other
                    });
                }
            }
            self.only_server()
        } else {
            self.server_catalog(&catalog)
        };
        Ok(server.map_or(Reference::Other, |server| {
            self.judge(Reference::Server(server), RemotePart::Table(table))
        }))
    }

    /// Where a change of a catalog runs. The query of a `CREATE TABLE AS` can run elsewhere.
    fn definition(&self, names: &Names<'_>, kind: &mut SqlStatementKind) -> Result<Reference> {
        let target = match &*kind {
            SqlStatementKind::Create(info) => self.create_target(info)?,
            SqlStatementKind::Drop(info) => self.drop_target(info)?,
            SqlStatementKind::Alter(info) => self.alter_target(info)?,
            _ => return Err(Error::internal("a definition that is none")),
        };
        let target = self.judge(target, RemotePart::Definition(kind));
        // The query runs once, so it matters where. Everything else a definition says belongs to
        // the catalog of the new entry, whatever it names.
        let SqlStatementKind::Create(info) = kind else {
            return Ok(target);
        };
        let CreateInfoKind::Table(table) = &mut info.kind else {
            return Ok(target);
        };
        let Some(query) = &mut table.query else {
            return Ok(target);
        };
        let rows = self.node(&mut names.child(), &mut query.node)?;
        let reference = target.merge(rows.clone());
        if !matches!(reference, Reference::Server(_)) {
            self.send_part(names, &mut query.node, &rows)?;
        }
        Ok(reference)
    }

    fn create_target(&self, info: &CreateInfo) -> Result<Reference> {
        match &info.kind {
            CreateInfoKind::Secret(_) | CreateInfoKind::Trigger(_) => Ok(Reference::Other),
            _ if info.temporary => Ok(Reference::Other),
            CreateInfoKind::Schema(_) => {
                // The path of a new schema starts with a catalog if it has several parts.
                let catalog = if info.catalog.is_empty() {
                    ByteString::new()
                } else {
                    self.context.resolve_qualification(&info.catalog, &info.schema).0
                };
                self.definition_target(&catalog, &SchemaKey::default(), Target::New, None, b"")
            }
            _ => {
                let (catalog, schema) = self.resolve_parts(&info.catalog, &info.schema)?;
                self.definition_target(&catalog, &schema, Target::New, None, b"")
            }
        }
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
            .filter(|catalog| pushdown(catalog).is_some())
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
                if pushdown(catalog).is_none() {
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

    fn run_query(&self, catalog: &Catalog, node: &mut QueryNode) -> Result<TableRef> {
        strip_catalog::strip_query(node, &catalog.name());
        let node = std::mem::replace(node, select_all(build::table_ref(TableRefKind::Empty)));
        remote(catalog)?.execute_query(&self.binder.context, node)
    }

    fn run_definition(&self, catalog: &Catalog, mut statement: SqlStatementKind) -> Result<TableRef> {
        let name = catalog.name();
        match &mut statement {
            SqlStatementKind::Create(info) => strip_catalog::strip_create(info, &name),
            SqlStatementKind::Drop(info) => strip_catalog::strip_drop(info, &name),
            SqlStatementKind::Alter(info) => strip_catalog::strip_alter(info, &name),
            _ => return Err(Error::internal("a definition that is none")),
        }
        remote(catalog)?.execute_definition(&self.binder.context, statement)
    }

    /// Sends `node`, a part of a statement that stays here, if `reference` is a server.
    fn send_part(&self, names: &Names<'_>, node: &mut QueryNode, reference: &Reference) -> Result<()> {
        let Reference::Server(catalog) = reference else {
            return Ok(());
        };
        // The part may read a CTE that is defined around it, which the server would not know.
        let has_ctes = names
            .ancestors()
            .flat_map(|names| names.ctes.iter())
            .any(|(_, cte)| !matches!(cte, Reference::Other));
        if !has_ctes {
            *node = select_all(self.run_query(catalog, node)?);
        }
        Ok(())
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

/// The query that runs `sql` at the server of `catalog` as it is written, for a client that is
/// connected to it (`Catalog::RemoteExecute(string)` in `ClientContext::SubmitStatement`).
pub fn run_as_written(catalog: &Catalog, sql: ByteString) -> Result<SqlStatementKind> {
    let server = server(catalog).ok_or_else(|| Error::internal("a catalog without a server"))?;
    Ok(select_from(function_table(server.execute_text(sql)?)))
}

/// The table that `call`, the call of a table function, returns.
pub fn function_table(call: ParsedExpression) -> TableRef {
    build::table_ref(TableRefKind::TableFunction(TableFunctionRef {
        function: Box::new(call),
        column_name_alias: Vec::new(),
        with_ordinality: OrdinalityType::WithoutOrdinality,
    }))
}

fn remote(catalog: &Catalog) -> Result<&dyn RemotePushdown> {
    pushdown(catalog).ok_or_else(|| Error::internal("a catalog without a server"))
}

/// Whether a client can connect to `catalog` (`RemoteCapability::CONNECT`).
pub fn can_connect(catalog: &Catalog) -> bool {
    server(catalog).is_some()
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
