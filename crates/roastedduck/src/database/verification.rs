//! DuckDB 2.0.1's statement verification (`ClientContext::StatementVerification` of
//! `client_verify.cpp`), selected by the `debug_verify_statement` setting: the statement
//! is replaced by its copy, its re-parsed text, its serialized and deserialized form, a
//! prepared statement with its constants as parameters, or is explained first.
use std::sync::atomic::Ordering;

use roastedduck_ast::{
    OrderByNode, ParsedExpression, ParsedExpressionKind, QueryNode, QueryNodeKind, ResultModifier, SqlStatementKind,
    TableRef, TableRefKind,
};
use roastedduck_common::ByteString;
use roastedduck_serde::binary::{BinaryDeserializer, BinarySerializer};
use roastedduck_serde::{SerializationOptions, StorageCompatibility};

use super::{Connection, Error, ErrorKind, Result, SqlStatement};

/// `DebugStatementVerification`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatementVerification {
    None,
    CopyStatement,
    ReparseStatement,
    SerializeStatement,
    PreparedStatement,
    ExplainStatement,
    ExplainSql,
    ExplainSqlStrict,
}

impl StatementVerification {
    /// `EnumUtil::FromString<DebugStatementVerification>` (case-insensitive).
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Some(match name.to_ascii_uppercase().as_str() {
            "NONE" => Self::None,
            "COPY_STATEMENT" => Self::CopyStatement,
            "REPARSE_STATEMENT" => Self::ReparseStatement,
            "SERIALIZE_STATEMENT" => Self::SerializeStatement,
            "PREPARED_STATEMENT" => Self::PreparedStatement,
            "EXPLAIN_STATEMENT" => Self::ExplainStatement,
            "EXPLAIN_SQL" => Self::ExplainSql,
            "EXPLAIN_SQL_STRICT" => Self::ExplainSqlStrict,
            _ => return None,
        })
    }
}

const PREPARED_NAME: &str = "__duckdb_verification_prepared_statement_";

/// The SQL text of a statement (`SQLStatement::ToString`), for the kinds roastedDuck can
/// render.
pub(crate) fn statement_to_sql(statement: &SqlStatement) -> Option<ByteString> {
    use SqlStatementKind as K;
    use roastedduck_ast::keyword::sql_identifier_bytes as ident;
    use roastedduck_ast::{TransactionModifierType, TransactionType};
    use roastedduck_common::byte_format as sql;
    Some(match &statement.kind {
        K::Select(select) => select.to_sql_bytes(),
        K::Insert(insert) => insert.to_sql_bytes(),
        K::Update(_) | K::Delete(_) | K::MergeInto(_) => {
            statement.kind.clone().into_dml_node()?.to_sql_bytes()
        }
        K::Set(set) => set_to_sql(set),
        K::Create(info) => {
            if let roastedduck_ast::CreateInfoKind::Secret(secret) = &info.kind {
                secret_for_reparse(info.on_conflict, secret)
            } else {
                info.to_sql()?
            }
        }
        K::Alter(info) => info.to_sql_bytes()?,
        K::Drop(info) => info.to_sql_bytes()?,
        K::Load(info) => info.to_sql_bytes(),
        K::Copy(info) => {
            let mut sql = info.to_sql_bytes();
            sql.push_bytes(b";");
            sql
        }
        K::Export(export) => export.to_sql_bytes(),
        K::Connect(statement) => statement.to_sql_bytes(),
        K::Disconnect => "DISCONNECT".into(),
        K::Passthrough => statement.query.clone(),
        K::Attach(attach) => attach.file_sql()?,
        K::Detach(detach) => detach.to_sql_bytes(),
        K::ExternalResource(statement) => statement.to_sql_bytes(),
        K::Prepare(prepare) => sql!(
            "PREPARE {} AS {}",
            ident(&prepare.name),
            statement_to_sql(&prepare.statement)?
        ),
        K::Execute(execute) => {
            let mut params: Vec<_> = execute.named_values.iter().collect();
            params.sort_by_key(|(name, _)| {
                name.to_str()
                    .ok()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(usize::MAX)
            });
            let args: Vec<_> = params
                .into_iter()
                .map(|(name, expr)| {
                    if name.iter().all(u8::is_ascii_digit) {
                        expr.to_sql_bytes()
                    } else {
                        sql!("{} := {expr}", ident(name))
                    }
                })
                .collect();
            let mut text = sql!("EXECUTE {}", ident(&execute.name));
            if !args.is_empty() {
                text.push_bytes(sql!("({})", ByteString::join(&args, ", ")));
            }
            text
        }
        K::Call(call) => sql!("CALL {}", call.function),
        K::Pragma(pragma) => {
            let mut args: Vec<_> = pragma
                .parameters
                .iter()
                .map(ParsedExpression::to_sql_bytes)
                .collect();
            for (key, value) in pragma.named_parameters.iter() {
                args.push(sql!("{}={value}", ident(key)));
            }
            let mut text = sql!("PRAGMA {}", ident(&pragma.name));
            if !args.is_empty() {
                text.push_bytes(sql!("({})", ByteString::join(&args, ", ")));
            }
            text
        }
        K::Transaction(tx) => match tx.transaction_type {
            TransactionType::BeginTransaction => match tx.modifier {
                TransactionModifierType::TransactionReadOnly => "BEGIN TRANSACTION READ ONLY".into(),
                TransactionModifierType::TransactionReadWrite => "BEGIN TRANSACTION READ WRITE".into(),
                TransactionModifierType::TransactionDefaultModifier => "BEGIN TRANSACTION".into(),
            },
            TransactionType::Commit => "COMMIT".into(),
            TransactionType::Rollback => "ROLLBACK".into(),
            TransactionType::Invalid => return None,
        },
        K::Vacuum(vacuum) => {
            let mut text = ByteString::from(if vacuum.options.vacuum {
                if vacuum.options.analyze {
                    "VACUUM ANALYZE"
                } else {
                    "VACUUM"
                }
            } else {
                "ANALYZE"
            });
            if let Some(table) = &vacuum.table_ref {
                text.push(b' ');
                text.push_bytes(table.to_sql_bytes());
                if !vacuum.columns.is_empty() {
                    let columns: Vec<_> = vacuum.columns.iter().map(|name| ident(name)).collect();
                    text.push_bytes(sql!("({})", ByteString::join(&columns, ", ")));
                }
            }
            text
        }
        _ => return None,
    })
}

/// Keep the unredacted secret expression private to verification. Never use
/// this renderer for catalog display, logging or statement descriptions.
fn secret_for_reparse(
    conflict: roastedduck_ast::OnCreateConflict,
    info: &roastedduck_ast::CreateSecretInfo,
) -> ByteString {
    use roastedduck_ast::keyword::sql_identifier_bytes as ident;
    use roastedduck_ast::{OnCreateConflict, SecretPersistType};
    use roastedduck_common::byte_format as sql;
    let mut text = ByteString::from("CREATE ");
    if conflict == OnCreateConflict::ReplaceOnConflict {
        text.push_bytes("OR REPLACE ");
    }
    text.push_bytes(match info.persist_type {
        SecretPersistType::Temporary => "TEMPORARY ",
        SecretPersistType::Persistent => "PERSISTENT ",
        SecretPersistType::Default => "",
    });
    text.push_bytes("SECRET ");
    if conflict == OnCreateConflict::IgnoreOnConflict {
        text.push_bytes("IF NOT EXISTS ");
    }
    if !info.name.is_empty() {
        text.push_bytes(ident(&info.name));
    }
    if !info.storage_type.is_empty() {
        text.push_bytes(sql!(" IN {}", ident(&info.storage_type)));
    }
    let mut options = Vec::new();
    for (name, expr) in [
        ("TYPE", &info.secret_type),
        ("PROVIDER", &info.provider),
        ("SCOPE", &info.scope),
    ] {
        if let Some(expr) = expr {
            options.push(sql!("{name} {expr}"));
        }
    }
    for (key, val) in info.options.iter() {
        options.push(sql!("{} {val}", ident(key)));
    }
    text.push_bytes(sql!(" ({})", ByteString::join(&options, ", ")));
    text
}

/// `SetVariableStatement::ToString` (`SET scope name TO value;`) and
/// `ResetVariableStatement::ToString` (`RESET scope name;`).
fn set_to_sql(set: &roastedduck_ast::SetStatement) -> ByteString {
    use roastedduck_ast::SetScope;
    let scope = match set.scope {
        SetScope::Automatic => "",
        SetScope::Local => "LOCAL",
        SetScope::Session => "SESSION",
        SetScope::Global => "GLOBAL",
        SetScope::Variable => "VARIABLE",
    };
    let name = roastedduck_ast::keyword::write_optionally_quoted_bytes(&set.name);
    match &set.value {
        Some(value) => roastedduck_common::byte_format!("SET {scope} {name} TO {};", value.to_sql_bytes()),
        None => roastedduck_common::byte_format!("RESET {scope} {name};"),
    }
}

impl Connection {
    /// `ClientContext::StatementVerification`: replaces `statement` as the
    /// `debug_verify_statement` setting says. `allow_nested_statements` is false while a
    /// statement expands into several, whose later parts bind only after the earlier ones
    /// ran.
    pub(super) fn verify_statement(
        &mut self,
        statement: &mut SqlStatement,
        allow_nested_statements: bool,
    ) -> Result<()> {
        if self.verification_running {
            return Ok(());
        }
        let verification = self.settings.statement_verification();
        if verification == StatementVerification::None {
            return Ok(());
        }
        self.verification_running = true;
        // Serializing, re-parsing and running nested statements recurse along it.
        let outcome = self.on_statement_stack(
            statement.depth,
            super::active_query::RunMode::MATERIALIZE,
            |connection, _| connection.verify_statement_as(verification, statement, allow_nested_statements),
        );
        self.verification_running = false;
        if !self.shares_interrupt {
            self.client.interrupt_flag().store(false, Ordering::Release);
        }
        outcome
    }

    fn verify_statement_as(
        &mut self,
        verification: StatementVerification,
        statement: &mut SqlStatement,
        allow_nested_statements: bool,
    ) -> Result<()> {
        match verification {
            StatementVerification::None => Ok(()),
            StatementVerification::CopyStatement => {
                // `SQLStatement::Copy`: a deep copy of the parse tree.
                let copy = statement.clone();
                replace_statement(statement, copy);
                Ok(())
            }
            StatementVerification::ReparseStatement => self.reparse_statement(statement),
            StatementVerification::SerializeStatement => serialize_statement(statement),
            StatementVerification::PreparedStatement => {
                if !allow_nested_statements || !matches!(statement.kind, SqlStatementKind::Select(_)) {
                    return Ok(());
                }
                if !statement.named_param_map.is_empty() {
                    return Ok(());
                }
                self.prepared_statement(statement)
            }
            StatementVerification::ExplainStatement
            | StatementVerification::ExplainSql
            | StatementVerification::ExplainSqlStrict => {
                let export_sql = verification != StatementVerification::ExplainStatement;
                if !allow_nested_statements
                    || (export_sql && !matches!(statement.kind, SqlStatementKind::Select(_)))
                    || matches!(statement.kind, SqlStatementKind::Explain(_))
                    || !statement.named_param_map.is_empty()
                {
                    return Ok(());
                }
                if export_sql {
                    return self.explain_sql_statement(statement, verification == StatementVerification::ExplainSql);
                }
                self.explain_statement(statement)
            }
        }
    }

    /// `REPARSE_STATEMENT`: the statement is parsed again from its text, identifiers kept
    /// as they were folded when it was first parsed.
    fn reparse_statement(&self, statement: &mut SqlStatement) -> Result<()> {
        let Some(text) = statement_to_sql(statement) else {
            return Err(Error::not_implemented(format!(
                "debug_verify_statement = 'reparse_statement': {} statements cannot be rendered as SQL yet",
                statement.statement_type().name()
            )));
        };
        let options = roastedduck_parser::ParserOptions {
            preserve_identifier_case: true,
            uppercase_identifiers: false,
            ..self.settings.parser_options()
        };
        let mut parsed = roastedduck_parser::parse_bytes_with_options(&text, &options)?;
        if parsed.len() != 1 {
            return Err(Error::internal("Re-parsing a statement did not produce one statement"));
        }
        let mut reparsed = parsed.remove(0);
        // These properties do not round-trip through the text.
        if let (SqlStatementKind::Update(new), SqlStatementKind::Update(old)) = (&mut reparsed.kind, &statement.kind) {
            new.prioritize_table_when_binding = old.prioritize_table_when_binding;
        }
        if let (SqlStatementKind::Transaction(new), SqlStatementKind::Transaction(old)) =
            (&mut reparsed.kind, &statement.kind)
        {
            new.invalidation_policy = old.invalidation_policy;
            new.auto_rollback = old.auto_rollback;
        }
        replace_statement(statement, reparsed);
        Ok(())
    }

    /// `PREPARED_STATEMENT`: `SELECT 'hello', 42` runs as `PREPARE p AS SELECT $1, $2`
    /// followed by `EXECUTE p('hello', 42)`.
    fn prepared_statement(&mut self, statement: &mut SqlStatement) -> Result<()> {
        let mut prepared = statement.clone();
        let mut constants = Constants::default();
        if let SqlStatementKind::Select(select) = &mut prepared.kind {
            constants.query_node(&mut select.node);
            for (name, _) in &constants.values {
                prepared.named_param_map.insert(name.clone(), 0);
                select.named_param_map.insert(name.clone(), 0);
            }
        }
        let name: ByteString =
            format!("{PREPARED_NAME}{}", roastedduck_parser::build::random_uuid()).into();
        let prepare = SqlStatement::new(SqlStatementKind::Prepare(roastedduck_ast::PrepareStatement {
            name: name.clone(),
            statement: Box::new(prepared),
        }));
        if let Err(error) = self.execute_statement(b"", prepare) {
            // Upstream is lenient here: only an internal error fails the verification.
            if error.kind() == ErrorKind::Internal {
                return Err(Error::new_bytes(
                    ErrorKind::Internal,
                    roastedduck_common::byte_format!("Failed prepare during verify: {}", error.raw_message()),
                ));
            }
            return Ok(());
        }
        let mut named_values = roastedduck_common::CaseInsensitiveMap::default();
        for (name, value) in constants.values {
            named_values.insert(name, value);
        }
        let execute = SqlStatement::new(SqlStatementKind::Execute(roastedduck_ast::ExecuteStatement {
            name,
            named_values,
        }));
        replace_statement(statement, execute);
        Ok(())
    }

    /// `EXPLAIN_SQL` / `EXPLAIN_SQL_STRICT`: the statement runs as the SQL `EXPLAIN (SQL)`
    /// exports from its optimized plan, in the transaction that EXPLAIN planned it in (the
    /// generated SQL encodes statistics of that snapshot). `EXPLAIN_SQL` keeps the original
    /// statement when the plan has no SQL form; `EXPLAIN_SQL_STRICT` fails then.
    fn explain_sql_statement(&mut self, statement: &mut SqlStatement, allow_unsupported_sql: bool) -> Result<()> {
        let shared_transaction = self.transactions.is_auto_commit();
        if shared_transaction {
            self.transactions.set_auto_commit(false);
        }
        let outcome = self.explain_sql_and_replace(statement, allow_unsupported_sql);
        if shared_transaction {
            if outcome.is_err() && self.transactions.has_current() {
                // `Rollback` returns to auto-commit itself.
                let _ = self.transactions.rollback();
            }
            // On success the transaction stays open and the verified statement commits it.
            self.transactions.set_auto_commit(true);
        }
        outcome
    }

    fn explain_sql_and_replace(&mut self, statement: &mut SqlStatement, allow_unsupported_sql: bool) -> Result<()> {
        let explain = SqlStatement::new(SqlStatementKind::Explain(roastedduck_ast::ExplainStatement {
            statement: Box::new(statement.clone()),
            explain_type: roastedduck_ast::ExplainType::ExplainSql,
            explain_format: roastedduck_ast::ExplainFormat::Default,
            allow_unsupported_sql,
        }));
        let profiler = self.settings.profiler.enable_profiler;
        self.settings.profiler.enable_profiler = false;
        let result = self.execute_statement(b"", explain);
        self.settings.profiler.enable_profiler = profiler;
        let result = result?;
        if result.row_count() == 0 {
            // Only `explain_sql` returns no row: the plan has no SQL form.
            return Ok(());
        }
        let sql = result.value(1, 0).to_varchar_bytes()?;
        if roastedduck_planner::operator::debug_plan_enabled() {
            eprintln!("--- explain_sql verification runs\n{}", String::from_utf8_lossy(sql.as_bytes()));
        }
        let options = roastedduck_parser::ParserOptions {
            preserve_identifier_case: true,
            uppercase_identifiers: false,
            ..self.settings.parser_options()
        };
        let mut parsed = roastedduck_parser::parse_bytes_with_options(&sql, &options)?;
        if parsed.len() != 1
            || !matches!(parsed[0].kind, SqlStatementKind::Select(_))
            || !parsed[0].named_param_map.is_empty()
        {
            return Err(Error::internal(
                "SQL export verification did not produce one parameter-free SELECT",
            ));
        }
        replace_statement(statement, parsed.remove(0));
        Ok(())
    }

    /// `EXPLAIN_STATEMENT`: the statement is explained first (with the profiler off); an
    /// error explaining it is the statement's error.
    fn explain_statement(&mut self, statement: &SqlStatement) -> Result<()> {
        let explain = SqlStatement::new(SqlStatementKind::Explain(roastedduck_ast::ExplainStatement {
            statement: Box::new(statement.clone()),
            explain_type: roastedduck_ast::ExplainType::ExplainStandard,
            explain_format: roastedduck_ast::ExplainFormat::Default,
            allow_unsupported_sql: false,
        }));
        let profiler = self.settings.profiler.enable_profiler;
        self.settings.profiler.enable_profiler = false;
        let result = self.execute_statement(b"", explain);
        self.settings.profiler.enable_profiler = profiler;
        result.map(|_| ())
    }
}

/// `ReplaceStatement`: the replacement keeps the text of the statement the user issued, so
/// that errors and logs report the original query.
fn replace_statement(statement: &mut SqlStatement, mut replacement: SqlStatement) {
    replacement.query = std::mem::take(&mut statement.query);
    replacement.location = statement.location;
    replacement.length = statement.length;
    replacement.depth = statement.depth;
    *statement = replacement;
}

/// `SERIALIZE_STATEMENT`: a binary serialization round trip at the latest storage
/// version, for the statements DuckDB serializes.
fn serialize_statement(statement: &mut SqlStatement) -> Result<()> {
    match &statement.kind {
        SqlStatementKind::Select(select) => {
            let serialized = BinarySerializer::serialize(
                select,
                SerializationOptions {
                    compatibility: StorageCompatibility::latest(),
                    ..SerializationOptions::default()
                },
            )?;
            let select: roastedduck_ast::SelectStatement = BinaryDeserializer::deserialize(&serialized)?;
            let mut deserialized = SqlStatement::new(SqlStatementKind::Select(select.clone()));
            deserialized.named_param_map = select.named_param_map;
            replace_statement(statement, deserialized);
            Ok(())
        }
        // DuckDB 2.0 serializes these as DML query nodes, which roastedDuck's statements
        // do not convert to yet.
        SqlStatementKind::Insert(_) | SqlStatementKind::Update(_) | SqlStatementKind::Delete(_) => {
            Err(Error::not_implemented(format!(
                "debug_verify_statement = 'serialize_statement': {} statements cannot be serialized yet",
                statement.statement_type().name()
            )))
        }
        _ => Ok(()),
    }
}

/// `PreparedStatementVerifier::ConvertConstants`, visiting what
/// `ParsedExpressionIterator` enumerates, in its order.
#[derive(Default)]
struct Constants {
    values: Vec<(ByteString, ParsedExpression)>,
}

impl Constants {
    fn all(&mut self, expressions: &mut [ParsedExpression]) {
        for expression in expressions {
            self.expression(expression);
        }
    }

    fn optional(&mut self, expression: &mut Option<Box<ParsedExpression>>) {
        if let Some(expression) = expression {
            self.expression(expression);
        }
    }

    fn orders(&mut self, orders: &mut [OrderByNode]) {
        for order in orders {
            self.expression(&mut order.expression);
        }
    }

    /// The `SET` expressions, then the condition, of an `UPDATE` or `DO UPDATE`.
    fn update_set_info(&mut self, set_info: &mut roastedduck_ast::UpdateSetInfo) {
        self.all(&mut set_info.expressions);
        self.optional(&mut set_info.condition);
    }

    /// `EnumerateQueryNodeChildren`.
    fn query_node(&mut self, node: &mut QueryNode) {
        match &mut node.kind {
            QueryNodeKind::RecursiveCte(cte) => {
                self.query_node(&mut cte.left);
                self.query_node(&mut cte.right);
            }
            QueryNodeKind::Select(select) => {
                self.all(&mut select.select_list);
                self.all(&mut select.group_expressions);
                self.optional(&mut select.where_clause);
                self.optional(&mut select.having);
                self.optional(&mut select.qualify);
                self.table_ref(&mut select.from_table);
            }
            QueryNodeKind::SetOperation(set_operation) => {
                for child in &mut set_operation.children {
                    self.query_node(child);
                }
            }
            QueryNodeKind::Update(update) => {
                self.table_ref(&mut update.table);
                if let Some(from) = &mut update.from_table {
                    self.table_ref(from);
                }
                self.update_set_info(&mut update.set_info);
                self.all(&mut update.returning_list);
            }
            QueryNodeKind::Delete(delete) => {
                self.table_ref(&mut delete.table);
                for using in &mut delete.using_clauses {
                    self.table_ref(using);
                }
                self.optional(&mut delete.condition);
                self.all(&mut delete.returning_list);
            }
            QueryNodeKind::Insert(insert) => {
                if let Some(select) = &mut insert.select_statement {
                    self.query_node(&mut select.node);
                }
                if let Some(table) = &mut insert.table_ref {
                    self.table_ref(table);
                }
                self.all(&mut insert.returning_list);
                if let Some(on_conflict) = &mut insert.on_conflict_info {
                    if let Some(set_info) = &mut on_conflict.set_info {
                        self.update_set_info(set_info);
                    }
                    self.optional(&mut on_conflict.condition);
                }
            }
            QueryNodeKind::Merge(merge) => {
                self.table_ref(&mut merge.target);
                self.table_ref(&mut merge.source);
                self.optional(&mut merge.join_condition);
                for (_, actions) in merge.actions.iter_mut() {
                    for action in actions {
                        self.optional(&mut action.condition);
                        if let Some(update_info) = &mut action.update_info {
                            self.update_set_info(update_info);
                        }
                        self.all(&mut action.expressions);
                    }
                }
                self.all(&mut merge.returning_list);
            }
            QueryNodeKind::Copy(copy) => {
                if let Some(select) = &mut copy.info.select_statement {
                    self.query_node(select);
                }
                self.optional(&mut copy.info.file_path_expression);
                for (_, option) in copy.info.parsed_options.iter_mut() {
                    if let Some(option) = option {
                        self.expression(option);
                    }
                }
            }
        }
        for modifier in &mut node.modifiers {
            match modifier {
                ResultModifier::Limit(limit) => {
                    self.optional(&mut limit.limit);
                    self.optional(&mut limit.offset);
                }
                ResultModifier::Order(order) => self.orders(&mut order.orders),
                ResultModifier::Distinct(distinct) => self.all(&mut distinct.distinct_on_targets),
            }
        }
        for (_, cte) in node.cte_map.map.iter_mut() {
            self.query_node(&mut cte.query_node);
        }
    }

    /// `EnumerateTableRefChildren`. Base tables and SHOW/SUMMARIZE references are
    /// not unfolded, so the names SUMMARIZE returns as data keep their constants.
    fn table_ref(&mut self, table: &mut TableRef) {
        match &mut table.kind {
            TableRefKind::ExpressionList(list) => {
                for row in &mut list.values {
                    self.all(row);
                }
            }
            TableRefKind::Join(join) => {
                self.table_ref(&mut join.left);
                self.table_ref(&mut join.right);
                self.optional(&mut join.condition);
            }
            TableRefKind::Pivot(pivot) => {
                self.table_ref(&mut pivot.source);
                self.all(&mut pivot.aggregates);
            }
            TableRefKind::Subquery(subquery) => self.query_node(&mut subquery.subquery.node),
            TableRefKind::TableFunction(function) => self.expression(&mut function.function),
            TableRefKind::BaseTable(_)
            | TableRefKind::Empty
            | TableRefKind::Show(_)
            | TableRefKind::ColumnData(_) => {}
        }
    }

    /// `ConvertConstants` over `EnumerateChildren`. A subquery expression exposes
    /// only its comparison child; the query inside it keeps its constants.
    fn expression(&mut self, expression: &mut ParsedExpression) {
        match &mut expression.kind {
            ParsedExpressionKind::Constant(constant) => {
                let index = self
                    .values
                    .iter()
                    .position(|(_, existing)| {
                        matches!(&existing.kind, ParsedExpressionKind::Constant(value) if value.literal == constant.literal)
                    })
                    .unwrap_or(self.values.len());
                let identifier: ByteString = (index + 1).to_string().into();
                if index == self.values.len() {
                    let mut value = expression.clone();
                    value.alias.clear();
                    self.values.push((identifier.clone(), value));
                }
                *expression = ParsedExpression {
                    expression_type: roastedduck_ast::ExpressionType::ValueParameter,
                    alias: expression.alias.clone(),
                    query_location: None,
                    kind: ParsedExpressionKind::Parameter(roastedduck_ast::ParameterExpression {
                        identifier,
                    }),
                    query_location_length: 0,
                };
            }
            ParsedExpressionKind::Between(between) => {
                self.expression(&mut between.input);
                self.expression(&mut between.lower);
                self.expression(&mut between.upper);
            }
            ParsedExpressionKind::Case(case) => {
                for check in &mut case.case_checks {
                    self.expression(&mut check.when_expr);
                    self.expression(&mut check.then_expr);
                }
                self.expression(&mut case.else_expr);
            }
            ParsedExpressionKind::Cast(cast) => self.expression(&mut cast.child),
            ParsedExpressionKind::Collate(collate) => self.expression(&mut collate.child),
            ParsedExpressionKind::Comparison(comparison) => {
                self.expression(&mut comparison.left);
                self.expression(&mut comparison.right);
            }
            ParsedExpressionKind::Conjunction(conjunction) => self.all(&mut conjunction.children),
            ParsedExpressionKind::Function(function) => {
                for argument in &mut function.arguments {
                    self.expression(&mut argument.expression);
                }
                self.optional(&mut function.filter);
                self.orders(&mut function.order_bys.orders);
            }
            ParsedExpressionKind::Type(ty) => self.all(&mut ty.children),
            ParsedExpressionKind::Lambda(lambda) => {
                self.expression(&mut lambda.lhs);
                self.expression(&mut lambda.expr);
            }
            ParsedExpressionKind::Operator(operator) => self.all(&mut operator.children),
            ParsedExpressionKind::Star(star) => {
                self.optional(&mut star.expr);
                for (_, replacement) in star.replace_list.iter_mut() {
                    self.expression(replacement);
                }
            }
            // `ConvertConstants` of 2.0.1 also converts the subquery's constants.
            ParsedExpressionKind::Subquery(subquery) => {
                self.query_node(&mut subquery.subquery.node);
                self.optional(&mut subquery.child);
            }
            ParsedExpressionKind::Window(window) => {
                self.all(&mut window.partitions);
                self.orders(&mut window.orders);
                for argument in &mut window.arguments {
                    self.expression(&mut argument.expression);
                }
                self.optional(&mut window.filter_expr);
                self.optional(&mut window.start_expr);
                self.optional(&mut window.end_expr);
                self.orders(&mut window.arg_orders);
            }
            ParsedExpressionKind::ColumnRef(_)
            | ParsedExpressionKind::Default
            | ParsedExpressionKind::LambdaRef(_)
            | ParsedExpressionKind::Parameter(_)
            | ParsedExpressionKind::PositionalReference(_)
            | ParsedExpressionKind::Bound(_) => {}
        }
    }
}
