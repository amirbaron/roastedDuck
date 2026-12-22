//! Running statements at the server (`PostgresCatalog::RemoteExecute`).
//!
//! The planner finds the statements that only use tables of one server. [`capabilities`] says
//! which of them the server knows, and [`writer`] writes them so that their results are those
//! that they have here. What cannot be written runs here, with scans of the tables.
use roastedduck_ast::{
    AggregateHandling, CreateInfoKind, ExpressionType, ParsedExpression, ParsedExpressionKind, QueryNode,
    QueryNodeKind, ResultModifier, SelectStatement, SqlStatementKind, SubqueryRef, TableRef, TableRefKind,
    TypeExpression, build,
};
use roastedduck_catalog::backend::{RemotePart, RemotePushdown, RemoteServer};
use roastedduck_common::{ByteString, CaseInsensitiveMap, Error, Result};
use roastedduck_function::{FunctionClient, SettingScope};
use roastedduck_planner::ClientContext;
use roastedduck_planner::remote_pushdown::{BoundQuery, bind_query, function_table};
use roastedduck_postgres::{TextResult, debug};
use roastedduck_types::{LogicalType, Value};
use std::any::Any;
use std::sync::Arc;

use super::attach::TextMode;
use super::catalog::PgCatalog;
use super::literal;
use super::settings::{self, QueryMode};
use super::version::Version;

mod capabilities;
mod constants;
mod writer;

pub(super) use capabilities::Server;
pub(super) use writer::Changed;
use writer::{Failure, Statement, qualify_tables};

/// The alias of the result of a statement.
const RESULT: &str = "postgres_query";

/// What a server can do for statements.
#[derive(Clone, Copy, Debug)]
pub(super) struct Pushdown {
    server: Server,
    /// A table can be read by several threads, which a query cannot.
    has_parallel_scans: bool,
}

impl Pushdown {
    /// `None` if statements are to run here.
    pub fn new(
        client: &FunctionClient,
        version: Version,
        read_only: bool,
        text_mode: TextMode,
        query: impl FnOnce(&str) -> Result<TextResult>,
    ) -> Result<Option<Self>> {
        if !settings::flag(client, "pg_enable_remote_pushdown", true) || version.redshift() {
            return Ok(None);
        }
        let is_text = QueryMode::of(client)?.is_text(text_mode, version, client);
        let provider = if version.before(15, 0) {
            "'c'"
        } else {
            "datlocprovider::text"
        };
        let locale = if version.before(17, 0) {
            "NULL"
        } else {
            "datlocale"
        };
        let result = query(&format!(
            "SELECT datcollate, datctype, {provider}, {locale}, pg_encoding_to_char(encoding) \
             FROM pg_database WHERE datname = current_database()"
        ));
        let mut server = Server {
            version,
            binary_collation: false,
            maps_unicode_case: false,
            is_unicode: false,
            read_only,
            writer_orders: true,
        };
        // Without an answer nothing is assumed.
        if let Ok(result) = result {
            let text = |column| result.get(0, column).unwrap_or_default();
            server.is_unicode = text(4).eq_ignore_ascii_case("UTF8");
            // `lower` only changes the letters of ASCII without a language.
            let has_language = |name: &str| {
                !["C", "POSIX"]
                    .iter()
                    .any(|plain| name.eq_ignore_ascii_case(plain))
            };
            match text(2) {
                // The server's own collations go by code points.
                "b" => {
                    server.binary_collation = true;
                    server.maps_unicode_case = server.is_unicode && has_language(text(3));
                }
                "c" => {
                    server.binary_collation = ["C", "POSIX", "C.UTF-8", "C.UTF8"]
                        .iter()
                        .any(|binary| text(0).eq_ignore_ascii_case(binary));
                    server.maps_unicode_case = server.is_unicode && has_language(text(1));
                }
                // ICU looks at the letters around one: a sigma at the end of a word is another.
                _ => {}
            }
        }
        Ok(Some(Self {
            server,
            has_parallel_scans: settings::flag(client, "pg_use_ctid_scan", true)
                && !is_text
                && version.major() >= 14,
        }))
    }

    pub const fn server(&self) -> &Server {
        &self.server
    }
    pub const fn has_parallel_scans(&self) -> bool {
        self.has_parallel_scans
    }
}

impl PgCatalog {
    /// The statements to run before one that a query is rewritten to.
    fn preliminary(context: &ClientContext, statement: &mut Statement) -> Result<Vec<String>> {
        let mut before = Vec::new();
        if statement.needs_time_zone
            && let Some(time_zone) = settings::text(&context.function_client, "TimeZone")?
            && !time_zone.is_empty()
        {
            // It holds until the end of the transaction.
            before.push(format!("SET LOCAL TimeZone = {}", literal(&time_zone)));
        }
        before.append(&mut statement.before);
        Ok(before)
    }

    /// `postgres_query(database, sql, name = value, …)`
    fn query_call(&self, sql: &str, before: &[String], flags: &[(&str, bool)]) -> Result<ParsedExpression> {
        let text = |text: &str| ParsedExpression::constant(Value::varchar(text));
        let named = |name: &str, value: &Value| -> Result<ParsedExpression> {
            Ok(ParsedExpression::comparison(
                ExpressionType::CompareEqual,
                ParsedExpression::column_ref([name]),
                ParsedExpression::from_value(value)?,
            ))
        };
        let mut arguments = vec![text(&self.name()?), text(sql)];
        if !before.is_empty() {
            let before = before.iter().map(Value::varchar).collect();
            arguments.push(named(
                "preliminary_queries",
                &Value::list(LogicalType::VARCHAR, before),
            )?);
        }
        for (name, value) in flags {
            arguments.push(named(name, &Value::boolean(*value))?);
        }
        Ok(ParsedExpression::function("postgres_query", arguments))
    }
}

fn client_context(context: &dyn Any) -> Result<&Arc<ClientContext>> {
    context
        .downcast_ref()
        .ok_or_else(|| Error::internal("remote pushdown without a client context"))
}

pub(super) fn subquery(node: QueryNode) -> TableRef {
    build::table_ref(TableRefKind::Subquery(SubqueryRef {
        subquery: Box::new(SelectStatement {
            node: Box::new(node),
            named_param_map: CaseInsensitiveMap::default(),
        }),
        column_name_alias: Vec::new(),
    }))
}

/// `SELECT CAST(postgres_query.c0 AS …) AS …, … FROM postgres_query(…)`: the result with the
/// names and types that it has here.
fn typed_result(call: ParsedExpression, bound: BoundQuery) -> TableRef {
    let mut table = function_table(call);
    let columns: Vec<_> = (0..bound.types.len())
        .map(|index| ByteString::from(format!("c{index}")))
        .collect();
    let mut select = build::select_node();
    for ((ty, name), column) in bound.types.into_iter().zip(bound.names).zip(&columns) {
        let mut value = ParsedExpression::column_ref([RESULT.into(), column.clone()]);
        if TypeExpression::from_logical_type(&ty).is_ok() {
            value = ParsedExpression::cast(value, ty);
        }
        select.select_list.push(value.with_alias(name));
    }
    table.alias = RESULT.into();
    if let TableRefKind::TableFunction(function) = &mut table.kind {
        function.column_name_alias = columns;
    }
    select.from_table = Box::new(table);
    subquery(build::query_node(QueryNodeKind::Select(Box::new(select))))
}

fn is_column(expression: &ParsedExpression) -> bool {
    matches!(expression.kind, ParsedExpressionKind::ColumnRef(_))
}

fn is_constant(expression: &ParsedExpression) -> bool {
    matches!(expression.kind, ParsedExpressionKind::Constant(_))
}

/// Whether a scan can apply this filter.
fn is_simple_filter(filter: &ParsedExpression) -> bool {
    match &filter.kind {
        ParsedExpressionKind::Conjunction(conjunction) => conjunction.children.iter().all(is_simple_filter),
        ParsedExpressionKind::Comparison(comparison) => {
            let (left, right) = (&comparison.left, &comparison.right);
            (is_column(left) && is_constant(right)) || (is_constant(left) && is_column(right))
        }
        ParsedExpressionKind::Operator(operator) => match (filter.expression_type, &*operator.children) {
            (ExpressionType::OperatorIsNull | ExpressionType::OperatorIsNotNull, [operand]) => {
                is_column(operand)
            }
            (ExpressionType::CompareIn, [operand, values @ ..]) => {
                is_column(operand) && values.iter().all(is_constant)
            }
            _ => false,
        },
        _ => false,
    }
}

/// Whether a query only reads a table, which several threads do faster than the server.
fn is_scan(node: &QueryNode) -> bool {
    let QueryNodeKind::Select(select) = &node.kind else {
        return false;
    };
    let is_plain = node.cte_map.map.is_empty()
        && select.group_sets.is_empty()
        && select.having.is_none()
        && select.qualify.is_none()
        && select.sample.is_none()
        && select.aggregate_handling == AggregateHandling::StandardHandling
        && select.from_table.sample.is_none()
        && matches!(select.from_table.kind, TableRefKind::BaseTable(_));
    is_plain
        && node
            .modifiers
            .iter()
            .all(|modifier| matches!(modifier, ResultModifier::Limit(limit) if limit.offset.is_none()))
        && select
            .select_list
            .iter()
            .all(|column| is_column(column) || matches!(column.kind, ParsedExpressionKind::Star(_)))
        && select.where_clause.as_deref().is_none_or(is_simple_filter)
}

/// Whether a query changes rows, and if so, whether it returns columns of them.
fn changes_rows(node: &QueryNode) -> Option<bool> {
    let returning = match &node.kind {
        QueryNodeKind::Update(update) => &update.returning_list,
        QueryNodeKind::Delete(delete) => &delete.returning_list,
        QueryNodeKind::Insert(insert) => &insert.returning_list,
        QueryNodeKind::Merge(merge) => &merge.returning_list,
        _ => return None,
    };
    Some(!returning.is_empty())
}

fn creates_from_query(statement: &SqlStatementKind) -> bool {
    matches!(
        statement,
        SqlStatementKind::Create(create)
            if matches!(&create.kind, CreateInfoKind::Table(table) if table.query.is_some())
    )
}

/// Whether the database has a `default_collation`. That of a session is only looked at when the
/// statement is written.
fn has_collation(context: &dyn Any) -> bool {
    let settings = client_context(context)
        .ok()
        .and_then(|context| context.function_client.settings());
    let setting = settings.and_then(|settings| settings.current_setting_scope("default_collation"));
    matches!(setting, Some((value, SettingScope::Global)) if value.as_str().is_some_and(|name| !name.is_empty()))
}

fn definition_sql(statement: &SqlStatementKind) -> Option<ByteString> {
    match statement {
        SqlStatementKind::Create(create) => create.to_sql(),
        SqlStatementKind::Drop(drop) => drop.to_sql_bytes(),
        SqlStatementKind::Alter(alter) => alter.to_sql_bytes(),
        _ => None,
    }
}

impl RemoteServer for PgCatalog {
    fn display_name(&self) -> ByteString {
        self.connect_display().into()
    }

    fn execute_text(&self, sql: ByteString) -> Result<ParsedExpression> {
        let sql = std::str::from_utf8(&sql)
            .map_err(|_| Error::invalid_input("Invalid UTF-8 in a Postgres query"))?;
        self.query_call(sql, &[], &[("suppress_dml_output", true)])
    }

    fn pushdown(&self) -> Option<&dyn RemotePushdown> {
        self.pushdown_server()?;
        Some(self)
    }
}

impl RemotePushdown for PgCatalog {
    fn refusal(&self, context: &dyn Any, part: RemotePart) -> Option<String> {
        let Some(server) = self.pushdown_server() else {
            return Some(String::new());
        };
        let (is_supported, note) = match part {
            RemotePart::Expression(expression) => {
                (server.supports_expression(expression), "expression not supported")
            }
            RemotePart::Table(table) => (
                capabilities::supports_table(table),
                "table reference not supported",
            ),
            RemotePart::Query(node) => (server.supports_query(node), "query not supported"),
            // The strings in the query are compared with the collation. The table is made here,
            // and the query, a statement of its own then, runs here as well.
            RemotePart::Definition(statement) if creates_from_query(statement) && has_collation(context) => {
                (false, "statement not supported, default_collation is set")
            }
            RemotePart::Definition(statement) => {
                (server.supports_statement(statement), "statement not supported")
            }
        };
        if is_supported {
            return None;
        }
        // The text is only for the log.
        if !debug::enabled() {
            return Some(String::new());
        }
        let sql = match part {
            RemotePart::Expression(expression) => expression.to_sql_bytes(),
            RemotePart::Table(table) => table.to_sql_bytes(),
            RemotePart::Query(node) => node.to_sql_bytes(),
            RemotePart::Definition(statement) => definition_sql(statement).unwrap_or_default(),
        };
        Some(format!("{note}: {}", String::from_utf8_lossy(&sql)))
    }

    fn log_refusal(&self, note: &str) {
        debug::print(&format!("Remote pushdown: {note}"));
    }

    fn execute_query(&self, context: &dyn Any, node: QueryNode) -> Result<TableRef> {
        let context = client_context(context)?;
        let mut local = node.clone();
        qualify_tables(&mut local, &self.name()?);
        if self.has_parallel_scans() && is_scan(&node) {
            return Ok(subquery(local));
        }
        if !context.config.default_collation.is_empty() {
            self.log_refusal("executing locally, default_collation is set");
            return Ok(subquery(local));
        }
        let bound = match bind_query(context, local.clone()) {
            Ok(bound) => bound,
            // It fails again, with the right place in the statement.
            Err(error) => {
                self.log_refusal(&format!("executing locally, the query cannot be bound: {error}"));
                return Ok(subquery(local));
            }
        };
        let mut statement = match writer::query(context, self, &node, bound.types.clone()) {
            Ok(statement) => statement,
            Err(Failure::NotSupported(reason)) => {
                self.log_refusal(&format!("executing locally, {reason}"));
                return Ok(subquery(local));
            }
            Err(Failure::Failed(error)) => return Err(error),
        };
        let before = Self::preliminary(context, &mut statement)?;
        let returns = changes_rows(&node);
        let mut flags = vec![("modifies_database", returns.is_some())];
        if returns == Some(false) {
            flags.push(("return_changed_rows", true));
        }
        Ok(typed_result(
            self.query_call(&statement.sql, &before, &flags)?,
            bound,
        ))
    }

    fn execute_definition(&self, context: &dyn Any, statement: SqlStatementKind) -> Result<TableRef> {
        let context = client_context(context)?;
        let mut statement = match writer::definition(context, self, &statement) {
            Ok(statement) => statement,
            Err(Failure::NotSupported(reason)) => {
                return Err(Error::not_implemented(format!(
                    "The statement cannot be executed in Postgres ({reason}) - use \"SET pg_enable_remote_pushdown = \
                     false\" before attaching the database to execute it without remote pushdown"
                )));
            }
            Err(Failure::Failed(error)) => return Err(error),
        };
        let before = Self::preliminary(context, &mut statement)?;
        for (changed, schema, name) in &statement.changed {
            self.forget(*changed, schema, name);
        }
        let output = if statement.counts_rows {
            "return_changed_rows"
        } else {
            "suppress_dml_output"
        };
        // It may be about what the statements before it make, so it cannot be prepared first.
        let flags = [("prepare", false), ("modifies_database", true), (output, true)];
        Ok(function_table(self.query_call(
            &statement.sql,
            &before,
            &flags,
        )?))
    }
}
