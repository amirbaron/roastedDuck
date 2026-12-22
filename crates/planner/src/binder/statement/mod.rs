//! Statements (DuckDB's `planner/binder/statement`): SELECT, EXPLAIN, SET/RESET, PRAGMA,
//! transaction statements, PREPARE/EXECUTE/DEALLOCATE, CALL, CREATE/DROP and
//! INSERT/UPDATE/DELETE. Other statements report `Not implemented`.

use std::sync::Arc;

use roastedduck_ast::{
    CatalogType as AstCatalogType, DropInfo, ExecuteStatement, ExplainStatement, ExpressionType, PragmaInfo,
    PrepareStatement, SetScope, SetStatement, SqlStatement, SqlStatementKind, TransactionInfo,
    TransactionType,
};
use roastedduck_common::{CaseInsensitiveMap, Error, Result};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

mod alter;
pub(crate) use alter::bind_alter;
mod alter_struct;
pub(super) mod copy;
mod create;
mod create_index;
mod create_macro;
mod create_trigger;
mod trigger_expansion;
mod export;
mod external_resource;
pub(super) mod merge_into;
pub(super) mod modify;
mod table;
pub(crate) use table::bind_constraints;

pub(crate) use create::bind_create_table_info;
pub use create::{bind_remote_table, bind_view, rebind_table_dependencies};
pub use create_index::bind_index_expressions;

use super::query_node::{bind_node, bind_statement_with_ctes};
use super::{BindScope, Binder, BoundStatement};
use crate::expression::BoundParameterData;
use crate::expression_binder::{ConstantBinder, ExpressionBinder};
use crate::operator::{LogicalGet, LogicalKind, LogicalOperator};
use crate::planner::Planner;
use crate::prepared::StatementReturnType;

fn success(plan: LogicalOperator) -> BoundStatement {
    BoundStatement::new(plan, vec!["Success".into()], vec![LogicalType::BOOLEAN])
}

/// The table function of a plan that only passes on its rows (`GetPassthroughTableFunctionGet`).
fn passthrough_get(plan: &LogicalOperator) -> Option<&LogicalGet> {
    match (&plan.kind, plan.children.as_slice()) {
        (LogicalKind::Get(get), _) => Some(get),
        (LogicalKind::Projection { .. }, [child]) => passthrough_get(child),
        _ => None,
    }
}

/// Binds any statement (DuckDB's `Binder::Bind(SQLStatement &)`).
pub fn bind_statement(scope: &mut BindScope<'_>, statement: &mut SqlStatement) -> Result<BoundStatement> {
    match &mut statement.kind {
        SqlStatementKind::Select(select) => {
            // A data-modifying CTE body binds as its statement and sets the return type
            // after this (`Bind(SelectStatement &)`): without `RETURNING`, the statement
            // returns changed rows.
            scope.with_properties(|properties| properties.return_type = StatementReturnType::QueryResult);
            let bound = bind_node(scope, &mut select.node)?;
            // A command that a function runs elsewhere has no rows to show.
            let return_type = passthrough_get(&bound.plan)
                .and_then(|get| get.bind_data.as_deref())
                .map(roastedduck_function::FunctionData::call_return_type)
                .unwrap_or_default();
            if return_type != StatementReturnType::QueryResult {
                scope.with_properties(|properties| properties.return_type = return_type);
            }
            Ok(bound)
        }
        SqlStatementKind::Explain(explain) => bind_explain(scope, explain),
        SqlStatementKind::Set(set) => bind_set(scope, set),
        SqlStatementKind::Transaction(info) => Ok(bind_transaction(scope, info)),
        SqlStatementKind::Prepare(prepare) => bind_prepare(scope, prepare),
        SqlStatementKind::Execute(execute) => bind_execute(scope, execute),
        SqlStatementKind::Drop(drop) if drop.catalog_type == AstCatalogType::PreparedStatement => {
            Ok(bind_deallocate(scope, drop))
        }
        SqlStatementKind::Pragma(pragma) => bind_pragma(scope, pragma),
        SqlStatementKind::Create(info) => create::bind_create(scope, info),
        SqlStatementKind::Drop(drop) => create::bind_drop(scope, drop),
        SqlStatementKind::Insert(insert) => {
            let cte_map = std::mem::take(&mut insert.cte_map);
            bind_statement_with_ctes(scope, &cte_map, &mut |scope| modify::bind_insert(scope, insert))
        }
        SqlStatementKind::Update(update) => {
            let cte_map = std::mem::take(&mut update.cte_map);
            bind_statement_with_ctes(scope, &cte_map, &mut |scope| modify::bind_update(scope, update))
        }
        SqlStatementKind::Delete(delete) => {
            let cte_map = std::mem::take(&mut delete.cte_map);
            bind_statement_with_ctes(scope, &cte_map, &mut |scope| modify::bind_delete(scope, delete))
        }
        SqlStatementKind::MergeInto(merge_into) => {
            let cte_map = std::mem::take(&mut merge_into.cte_map);
            bind_statement_with_ctes(scope, &cte_map, &mut |scope| {
                merge_into::bind_merge_into(scope, merge_into)
            })
        }
        SqlStatementKind::Call(call) => bind_call(scope, call),
        SqlStatementKind::Alter(info) => alter::bind_alter(scope, info),
        SqlStatementKind::Attach(info) => bind_attach(scope, info),
        SqlStatementKind::Connect(statement) => bind_connect(scope, statement),
        SqlStatementKind::Disconnect => {
            scope.with_properties(|properties| {
                properties.requires_valid_transaction = false;
                properties.return_type = StatementReturnType::Nothing;
            });
            Ok(success(LogicalOperator::new(LogicalKind::Disconnect)))
        }
        SqlStatementKind::ExternalResource(statement) => {
            external_resource::bind_external_resource(scope, statement)
        }
        SqlStatementKind::Detach(info) => Ok(bind_detach(scope, info)),
        SqlStatementKind::Load(info) => Ok(bind_load(scope, info)),
        SqlStatementKind::UpdateExtensions(info) => Ok(BoundStatement::new(
            LogicalOperator::new(LogicalKind::UpdateExtensions(info.clone())),
            [
                "extension_name",
                "repository",
                "update_result",
                "previous_version",
                "current_version",
            ]
            .map(Into::into)
            .to_vec(),
            vec![LogicalType::VARCHAR; 5],
        )),
        SqlStatementKind::Copy(info) => copy::bind_copy(scope, info),
        SqlStatementKind::Export(export) => export::bind_export(scope, export),
        SqlStatementKind::Vacuum(info) => bind_vacuum(scope, info),
        other => Err(Error::not_implemented(roastedduck_common::byte_format!(
            "Unimplemented statement type \"{}\" for Bind",
            other.statement_type().name()
        ))),
    }
}

/// `VACUUM` / `ANALYZE` (DuckDB's `Binder::Bind(VacuumStatement &)`): the table and
/// columns are checked; the statistics DuckDB recomputes are not kept here.
fn bind_vacuum(scope: &mut BindScope<'_>, info: &mut roastedduck_ast::VacuumInfo) -> Result<BoundStatement> {
    scope.with_properties(|properties| properties.return_type = StatementReturnType::Nothing);
    let names = vec!["Success".into()];
    let types = vec![LogicalType::BOOLEAN];
    let Some(table_ref) = info.table_ref.as_mut().filter(|_| info.has_table) else {
        let plan = LogicalOperator::new(LogicalKind::EmptyResult {
            return_types: types.clone(),
            bindings: vec![crate::ColumnBinding::new(0, 0)],
        });
        return Ok(BoundStatement::new(plan, names, types));
    };
    // `Binder::BindVacuumTable`: the vacuum sinks a scan of the analyzed columns.
    let mut bound = super::tableref::bind_table_ref(scope, table_ref)?;
    let base_tables = || Error::binder("Can only vacuum or analyze base tables");
    let LogicalKind::Get(get) = &mut bound.plan.kind else {
        return Err(base_tables());
    };
    let Some(entry) = get.table.clone() else {
        return Err(base_tables());
    };
    let roastedduck_catalog::EntryKind::Table(table) = &entry.kind else {
        return Err(base_tables());
    };
    if info.columns.is_empty() {
        info.columns = table
            .physical_columns()
            .map(|(_, _, column)| column.name.clone())
            .collect();
    }
    let mut column_ids = Vec::with_capacity(info.columns.len());
    let mut column_id_map = Vec::with_capacity(info.columns.len());
    let mut select_list = Vec::with_capacity(info.columns.len());
    for name in &info.columns {
        let Some((logical, column)) = table.column(name) else {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Column with name \"{name}\" does not exist"
            )));
        };
        if column.generated.is_some() {
            return Err(Error::new_bytes(
                roastedduck_common::ErrorKind::Binder,
                [
                    "cannot vacuum or analyze generated column \"".as_bytes(),
                    column.name.as_bytes(),
                    "\" - specify non-generated columns to vacuum or analyze".as_bytes(),
                ]
                .concat(),
            ));
        }
        if column_ids
            .iter()
            .any(|existing: &crate::operator::ColumnIndex| existing.index as usize == logical)
        {
            return Err(Error::binder(
                "cannot vacuum or analyze the same column twice, i.e., there is a duplicate entry in the list of column names",
            ));
        }
        let binding = crate::ColumnBinding::new(get.table_index, column_ids.len() as u64);
        select_list.push(crate::expression::Expression::column_ref(
            column.name.clone(),
            column.logical_type.clone(),
            binding,
            0,
        ));
        column_ids.push(crate::operator::ColumnIndex::new(logical as u64));
        column_id_map.push(table.logical_to_physical(logical).unwrap_or(logical));
    }
    get.shared_column_ids = None;
    get.column_ids = column_ids;
    let projection = LogicalOperator::projection(scope.generate_table_index(), select_list, bound.plan);
    let mut plan = LogicalOperator::new(LogicalKind::Vacuum(Box::new(crate::operator::LogicalVacuum {
        table: entry,
        column_id_map,
        info: info.clone(),
    })));
    plan.add_child(projection);
    Ok(BoundStatement::new(plan, names, types))
}

/// `CALL function(...)` (DuckDB's `Binder::Bind(CallStatement &)`): bound as
/// `SELECT * FROM function(...)`.
fn bind_call(scope: &mut BindScope<'_>, call: &mut roastedduck_ast::CallStatement) -> Result<BoundStatement> {
    use roastedduck_ast::{
        AggregateHandling, CommonTableExpressionMap, OrdinalityType, ParsedExpression, ParsedExpressionKind,
        QueryNode, QueryNodeKind, SelectNode, StarExpression, TableFunctionRef, TableRef, TableRefKind,
    };
    let star = ParsedExpression::new(
        ExpressionType::Star,
        ParsedExpressionKind::Star(Box::new(StarExpression {
            relation_name: roastedduck_common::ByteString::new(),
            exclude_list: Vec::new(),
            replace_list: CaseInsensitiveMap::default(),
            rename_list: roastedduck_common::OrderedMap::default(),
            columns: false,
            expr: None,
        })),
    );
    let from_table = TableRef {
        external_dependency: roastedduck_ast::ExternalDependency::default(),
        alias: roastedduck_common::ByteString::new(),
        sample: None,
        query_location: None,
        kind: TableRefKind::TableFunction(TableFunctionRef {
            function: call.function.clone(),
            column_name_alias: Vec::new(),
            with_ordinality: OrdinalityType::WithoutOrdinality,
        }),
        query_location_length: 0,
    };
    let mut node = QueryNode {
        modifiers: Vec::new(),
        cte_map: CommonTableExpressionMap::default(),
        kind: QueryNodeKind::Select(Box::new(SelectNode {
            select_list: vec![star],
            from_table: Box::new(from_table),
            where_clause: None,
            group_expressions: Vec::new(),
            group_sets: Vec::new(),
            aggregate_handling: AggregateHandling::StandardHandling,
            having: None,
            sample: None,
            qualify: None,
        })),
    };
    scope.with_properties(|properties| properties.return_type = StatementReturnType::QueryResult);
    bind_node(scope, &mut node)
}

/// `EXPLAIN statement` (DuckDB's `Binder::Bind(ExplainStatement &)`).
fn bind_explain(scope: &mut BindScope<'_>, explain: &mut ExplainStatement) -> Result<BoundStatement> {
    let explain_sql = explain.explain_type == roastedduck_ast::ExplainType::ExplainSql;
    if explain_sql
        && !matches!(
            explain.statement.kind,
            SqlStatementKind::Select(_)
                | SqlStatementKind::Insert(_)
                | SqlStatementKind::Update(_)
                | SqlStatementKind::Delete(_)
                | SqlStatementKind::MergeInto(_)
        )
    {
        return Err(Error::not_implemented(
            "EXPLAIN (SQL) supports SELECT, VALUES, WITH, INSERT, UPDATE, DELETE and MERGE INTO statements only",
        ));
    }
    let config =
        roastedduck_function::text_renderer_config(scope.binder.context.function_client.settings().as_deref());
    explain
        .explain_format
        .check_presenter(config.presenter.is_some())?;
    let bound = bind_statement(scope, &mut explain.statement)?;
    // The unoptimized plan is rendered only when it is shown.
    let logical_plan_unopt = if explain.explain_type == roastedduck_ast::ExplainType::ExplainStandard
        && !explain.explain_format.renders_single_plan()
    {
        bound.plan.to_explain_string(explain.explain_format, &config)?
    } else {
        roastedduck_common::ByteString::new()
    };
    let (sql_output_names, allow_unsupported_sql) = if explain_sql {
        (bound.names.clone(), explain.allow_unsupported_sql)
    } else {
        (Vec::new(), false)
    };
    let plan = LogicalOperator::new(LogicalKind::Explain {
        explain_type: explain.explain_type,
        explain_format: explain.explain_format,
        logical_plan_unopt,
        sql_output_names,
        allow_unsupported_sql,
    })
    .with_children(vec![bound.plan]);
    scope.with_properties(|properties| properties.return_type = StatementReturnType::QueryResult);
    Ok(BoundStatement::new(
        plan,
        vec!["explain_key".into(), "explain_value".into()],
        vec![LogicalType::VARCHAR, LogicalType::VARCHAR],
    ))
}

/// `SET name = value` / `RESET name` (DuckDB's `Bind(SetVariableStatement &)` and
/// `Bind(ResetVariableStatement &)`).
fn bind_set(scope: &mut BindScope<'_>, set: &mut SetStatement) -> Result<BoundStatement> {
    scope.with_properties(|properties| properties.return_type = StatementReturnType::Nothing);
    let Some(value) = &mut set.value else {
        return Ok(success(LogicalOperator::new(LogicalKind::Reset {
            name: set.name.clone(),
            scope: set.scope,
        })));
    };
    if set.scope == SetScope::Variable {
        // The value is computed by running `SELECT value` when the statement executes.
        let select = roastedduck_ast::SelectNode {
            select_list: vec![(**value).clone()],
            from_table: Box::new(roastedduck_ast::TableRef {
                external_dependency: roastedduck_ast::ExternalDependency::default(),
                alias: roastedduck_common::ByteString::new(),
                sample: None,
                query_location: None,
                kind: roastedduck_ast::TableRefKind::Empty,
                query_location_length: 0,
            }),
            where_clause: None,
            group_expressions: Vec::new(),
            group_sets: Vec::new(),
            aggregate_handling: roastedduck_ast::AggregateHandling::StandardHandling,
            having: None,
            sample: None,
            qualify: None,
        };
        let mut node = roastedduck_ast::QueryNode {
            modifiers: Vec::new(),
            cte_map: roastedduck_ast::CommonTableExpressionMap::default(),
            kind: roastedduck_ast::QueryNodeKind::Select(Box::new(select)),
        };
        let bound = bind_node(scope, &mut node)?;
        if bound.types.len() > 1 {
            return Err(Error::binder("SET variable expected a single input"));
        }
        let plan = LogicalOperator::new(LogicalKind::Set {
            name: set.name.clone(),
            value: roastedduck_types::Value::null(LogicalType::SQLNULL),
            scope: set.scope,
        })
        .with_children(vec![bound.plan]);
        return Ok(success(plan));
    }
    let bound = {
        let (inner, outer) = scope.split();
        let mut binder = ConstantBinder::new(inner, outer, "SET value");
        binder.bind(value, true)?
    };
    if bound.has_parameter() {
        return Err(Error::not_implemented("SET statements cannot have parameters"));
    }
    let value = scope.context.evaluator.evaluate_scalar(&bound)?;
    Ok(success(LogicalOperator::new(LogicalKind::Set {
        name: set.name.clone(),
        value,
        scope: set.scope,
    })))
}

/// `ATTACH path AS name (options)` (DuckDB's `Binder::Bind(AttachStatement &)`): the
/// options are evaluated; a bare identifier is its own name as a string.
fn bind_attach(scope: &mut BindScope<'_>, info: &mut roastedduck_ast::AttachInfo) -> Result<BoundStatement> {
    // Not in an aborted transaction (`requires_valid_transaction` stays set).
    scope.with_properties(|properties| {
        properties.return_type = StatementReturnType::Nothing;
    });
    let mut bound_info = info.clone();
    // Resolve the path expression, if the parser set one.
    if let Some(mut parsed_path) = bound_info.parsed_path.take() {
        let bound = {
            let (inner, outer) = scope.split();
            let mut binder = ConstantBinder::new(inner, outer, "Attach path");
            binder.bind(&mut parsed_path, true)?
        };
        let path = scope.context.evaluator.evaluate_scalar(&bound)?;
        if path.is_null() {
            return Err(Error::binder("ATTACH path expression must not evaluate to NULL"));
        }
        bound_info.path = path.to_varchar_bytes()?;
    }
    let parsed = std::mem::take(&mut bound_info.parsed_options);
    for (name, expression) in parsed.iter() {
        let value = if let roastedduck_ast::ParsedExpressionKind::ColumnRef(column) = &expression.kind {
            if column.column_names.len() != 1 {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "ATTACH option \"{name}\": qualified column names are not supported"
                )));
            }
            roastedduck_types::Value::try_varchar(&column.column_names[0])?
        } else {
            let mut expression = expression.clone();
            let bound = {
                let (inner, outer) = scope.split();
                let mut binder = ConstantBinder::new(inner, outer, "ATTACH option");
                binder.bind(&mut expression, true)?
            };
            scope.context.evaluator.evaluate_scalar(&bound)?
        };
        if value.is_null() {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "NULL is not supported as a valid option for ATTACH option \"{name}\""
            )));
        }
        bound_info.options.insert(name.to_ascii_lowercase(), value);
    }
    // The external resource clause (`ATTACH TO [NEW TEMPORARY] EXTERNAL RESOURCE ...`).
    if let Some(external_resource) = bound_info.external_resource.as_deref_mut() {
        external_resource::bind_attach_external_resource(scope, external_resource)?;
    }
    Ok(success(LogicalOperator::new(LogicalKind::Attach(Box::new(
        bound_info,
    )))))
}

fn bind_connect(
    scope: &mut BindScope<'_>,
    statement: &roastedduck_ast::ConnectStatement,
) -> Result<BoundStatement> {
    scope.with_properties(|properties| properties.return_type = StatementReturnType::Nothing);
    let mut target = statement.info.clone();
    for (key, expr) in statement.parsed_options.iter() {
        let mut expr = expr.clone();
        let bound = {
            let (inner, outer) = scope.split();
            let mut binder = ConstantBinder::new(inner, outer, "Connect parameter");
            binder.bind(&mut expr, true)?
        };
        let value = scope.context.evaluator.evaluate_scalar(&bound)?;
        if value.is_null() {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "NULL is not supported as a valid option for CONNECT option \"{key}\""
            )));
        }
        target.options.insert(
            key.to_str()
                .map_err(|_| Error::binder("Invalid CONNECT option name"))?
                .to_owned(),
            value,
        );
    }
    if let Some(resource) = target.external_resource.as_deref_mut() {
        external_resource::bind_attach_external_resource(scope, resource)?;
    }
    Ok(success(LogicalOperator::new(LogicalKind::Connect(Box::new(
        target,
    )))))
}

/// `DETACH name` (DuckDB's `Binder::Bind(DetachStatement &)`).
fn bind_detach(scope: &BindScope<'_>, info: &roastedduck_ast::DetachInfo) -> BoundStatement {
    // Not in an aborted transaction (`requires_valid_transaction` stays set).
    scope.with_properties(|properties| {
        properties.return_type = StatementReturnType::Nothing;
    });
    success(LogicalOperator::new(LogicalKind::Detach(info.clone())))
}

/// `LOAD` / `INSTALL` (DuckDB's `Binder::Bind(LoadStatement &)`).
fn bind_load(scope: &BindScope<'_>, info: &roastedduck_ast::LoadInfo) -> BoundStatement {
    // `CREATE EXTENSION REPOSITORY` reports the repository as stored (`LoadInfo::GetResultTypes`).
    let creates_repository = info.load_type == roastedduck_ast::LoadType::CreateRepository;
    scope.with_properties(|properties| {
        properties.return_type = if creates_repository {
            StatementReturnType::QueryResult
        } else {
            StatementReturnType::Nothing
        };
    });
    let plan = LogicalOperator::new(LogicalKind::Load(Box::new(info.clone())));
    if creates_repository {
        return BoundStatement::new(
            plan,
            vec![
                "repository_name".into(),
                "prefix".into(),
                "key_fingerprints".into(),
            ],
            load_types(info),
        );
    }
    success(plan)
}

/// `LoadInfo::GetResultTypes`.
pub fn load_types(info: &roastedduck_ast::LoadInfo) -> Vec<LogicalType> {
    if info.load_type == roastedduck_ast::LoadType::CreateRepository {
        return vec![
            LogicalType::VARCHAR,
            LogicalType::VARCHAR,
            LogicalType::list(LogicalType::VARCHAR),
        ];
    }
    vec![LogicalType::BOOLEAN]
}

/// `BEGIN` / `COMMIT` / `ROLLBACK` (DuckDB's `Bind(TransactionStatement &)`).
fn bind_transaction(scope: &BindScope<'_>, info: &TransactionInfo) -> BoundStatement {
    scope.with_properties(|properties| {
        properties.requires_valid_transaction = info.transaction_type == TransactionType::BeginTransaction;
        properties.return_type = StatementReturnType::Nothing;
    });
    success(LogicalOperator::new(LogicalKind::Transaction {
        info: info.clone(),
    }))
}

/// `DEALLOCATE name` (DuckDB's `Bind(DropStatement &)` for prepared statements).
fn bind_deallocate(scope: &BindScope<'_>, drop: &DropInfo) -> BoundStatement {
    scope.with_properties(|properties| {
        properties.requires_valid_transaction = false;
        properties.return_type = StatementReturnType::Nothing;
    });
    success(LogicalOperator::new(LogicalKind::Deallocate {
        name: drop.name.clone(),
    }))
}

/// A pragma bound to its overload (DuckDB's `BoundPragmaInfo`).
#[derive(Debug)]
pub struct BoundPragmaInfo {
    /// Named arguments, evaluated and cast to the registered signature.
    pub named_parameters: Vec<(roastedduck_common::ByteString, Value)>,
    pub function: roastedduck_function::PragmaFunction,
    pub parameters: Vec<Value>,
}

/// `PRAGMA name(args)` without a result (DuckDB's `Bind(PragmaStatement &)`): a pragma
/// that stands for a query was replaced by it before binding.
fn bind_pragma(scope: &mut BindScope<'_>, pragma: &mut PragmaInfo) -> Result<BoundStatement> {
    let bound = bind_pragma_info(scope, pragma)?;
    if bound.function.query {
        return Err(Error::binder(
            "PRAGMA function does not have a function specified",
        ));
    }
    // A pragma call's result is a `Success` column without rows, which clients show
    // (`properties.return_type = QUERY_RESULT`).
    scope.with_properties(|properties| properties.return_type = StatementReturnType::QueryResult);
    Ok(success(LogicalOperator::new(LogicalKind::Pragma {
        name: pragma.name.clone(),
        parameters: bound.parameters,
    })))
}

/// DuckDB's `Binder::BindPragma`: the arguments are constants, and the catalog must hold
/// the pragma with an overload for them.
pub fn bind_pragma_info(scope: &mut BindScope<'_>, pragma: &mut PragmaInfo) -> Result<BoundPragmaInfo> {
    let mut bind = |parameter: &mut roastedduck_ast::ParsedExpression| {
        let (inner, outer) = scope.split();
        ConstantBinder::new(inner, outer, "PRAGMA value").bind(parameter, true)
    };
    let mut arguments = Vec::with_capacity(pragma.parameters.len() + pragma.named_parameters.len());
    for parameter in &mut pragma.parameters {
        arguments.push(bind(parameter)?);
    }
    let mut names = vec![roastedduck_common::ByteString::new(); arguments.len()];
    for (name, parameter) in pragma.named_parameters.iter_mut() {
        arguments.push(bind(parameter)?);
        names.push(name.to_owned());
    }
    let context = Arc::clone(&scope.context);
    let lookup = |if_exists| {
        context.get_entry(
            "",
            &roastedduck_ast::SchemaKey::main(),
            roastedduck_catalog::CatalogType::PragmaFunction,
            &pragma.name,
            if_exists,
        )
    };
    let entry = if let Some(entry) = lookup(true)? {
        entry
    } else {
        let table_function = context.get_entry(
            "",
            &roastedduck_ast::SchemaKey::main(),
            roastedduck_catalog::CatalogType::TableFunction,
            &pragma.name,
            true,
        )?;
        if table_function.is_some() {
            return Err(Error::catalog(roastedduck_common::byte_format!(
                "Pragma Function with name {0} does not exist, but a table function with the same name \
                 exists, try `CALL {0}(...)`",
                roastedduck_types::identifier::write_quoted_bytes(pragma.name.as_bytes(), b'"')
            )));
        }
        // The lookup again, for its error.
        lookup(false)?.ok_or_else(|| Error::internal("pragma lookup"))?
    };
    let roastedduck_catalog::EntryKind::PragmaFunction(functions) = &entry.entry.kind else {
        return Err(Error::internal(roastedduck_common::byte_format!(
            "\"{}\" is not a pragma",
            pragma.name
        )));
    };
    let call = crate::function_binder::FunctionBinder::new(&context).bind_constant_call(
        entry.entry.name(),
        &functions.functions,
        &arguments,
        &names,
    )??;
    Ok(BoundPragmaInfo {
        named_parameters: call.named_parameters,
        function: functions.functions[call.overload].clone(),
        parameters: call.parameters,
    })
}

/// `PREPARE name AS statement` (DuckDB's `Bind(PrepareStatement &)`).
fn bind_prepare(scope: &mut BindScope<'_>, prepare: &mut PrepareStatement) -> Result<BoundStatement> {
    let planner = Planner::new(Arc::clone(&scope.context));
    let kept_binds = scope.binder.lend_kept_binds().preparing();
    let prepared = planner.prepare_with_binds((*prepare.statement).clone(), kept_binds)?;
    scope.binder.keep_binds(&prepared.kept_binds);
    scope.with_properties(|properties| {
        properties.requires_valid_transaction = false;
        properties.bound_all_parameters = true;
        properties.parameter_count = 0;
        properties.return_type = StatementReturnType::Nothing;
    });
    Ok(success(LogicalOperator::new(LogicalKind::Prepare {
        name: prepare.name.clone(),
        prepared: Arc::new(prepared),
    })))
}

/// `PreparedStatement::VerifyParameters`: the supplied values name exactly the
/// statement's parameters (`MissingValuesException` / `ExcessValuesException`).
/// `expected` maps each parameter to its position in the statement.
pub fn verify_parameters<V, K: AsRef<[u8]>, L: AsRef<[u8]>>(
    provided: &roastedduck_common::CaseInsensitiveMap<V, K>,
    expected: &roastedduck_common::CaseInsensitiveMap<u64, L>,
) -> Result<()> {
    verify_parameters_with_variables(provided, expected, |_| false)
}

/// [`verify_parameters`] where a named parameter without a value may read a user variable
/// (`VerifyParameters` with a context): `has_variable` says whether one of that name
/// exists.
pub fn verify_parameters_with_variables<V, K: AsRef<[u8]>, L: AsRef<[u8]>>(
    provided: &roastedduck_common::CaseInsensitiveMap<V, K>,
    expected: &roastedduck_common::CaseInsensitiveMap<u64, L>,
    has_variable: impl Fn(&[u8]) -> bool,
) -> Result<()> {
    // The missing parameters in the order the statement declares them.
    let mut missing: Vec<_> = expected
        .iter_keys()
        .filter(|(name, _)| !provided.contains_key(name.as_ref()))
        .filter(|(name, _)| {
            !(crate::binder::expression::allows_user_variable_fallback(name.as_ref()) && has_variable(name.as_ref()))
        })
        .map(|(name, &position)| (position, roastedduck_common::ByteString::from(name.as_ref())))
        .collect();
    if expected.len() >= provided.len() {
        if !missing.is_empty() {
            missing.sort_by_key(|(position, _)| *position);
            let names: Vec<_> = missing.into_iter().map(|(_, name)| name).collect();
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "Values were not provided for the following parameters: {}",
                roastedduck_common::ByteString::join(&names, b", ")
            )));
        }
        return Ok(());
    }
    let mut names: Vec<_> = provided
        .iter_keys()
        .filter(|(name, _)| !expected.contains_key(name.as_ref()))
        .map(|(name, _)| roastedduck_common::ByteString::from(name.as_ref()))
        .collect();
    names.sort_unstable();
    names.dedup();
    Err(Error::invalid_input(roastedduck_common::byte_format!(
        "Parameter argument/count mismatch, identifiers of the excess parameters: {}",
        roastedduck_common::ByteString::join(&names, b", ")
    )))
}

/// `EXECUTE name(values)` (DuckDB's `Bind(ExecuteStatement &)`). The statement is bound
/// again with the values, so the plan uses them as constants.
fn bind_execute(scope: &mut BindScope<'_>, execute: &mut ExecuteStatement) -> Result<BoundStatement> {
    let Some(prepared) = scope.context.prepared_statements.get(&execute.name).cloned() else {
        return Err(Error::binder(roastedduck_common::byte_format!(
            "Prepared statement \"{}\" does not exist",
            execute.name
        )));
    };
    let variables = scope.context.user_variables.clone();
    verify_parameters_with_variables(
        &execute.named_values,
        &prepared.unbound_statement.named_param_map,
        |name| variables.get(name).is_some(),
    )?;
    // `PopulateMissingParameterValues`: a named parameter without a value takes the user
    // variable of its name.
    let names: Vec<roastedduck_common::ByteString> = prepared
        .unbound_statement
        .named_param_map
        .iter_keys()
        .map(|(name, _)| roastedduck_common::ByteString::from(name.as_ref()))
        .collect();
    for name in names {
        if execute.named_values.get(&name).is_none()
            && crate::binder::expression::allows_user_variable_fallback(&name)
            && let Some(value) = variables.get(&name)
        {
            execute
                .named_values
                .insert(name, roastedduck_ast::ParsedExpression::constant(value.clone()));
        }
    }
    prepared.check_parameter_count(execute.named_values.len())?;
    // DuckDB's `PreparedStatementData::Bind`: every parameter needs a value.
    for (identifier, _) in prepared.value_map.iter() {
        if execute.named_values.get(identifier).is_none() {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Could not find parameter with identifier {identifier}"
            )));
        }
    }
    let mut values = CaseInsensitiveMap::default();
    let mut constant_binder = Binder::new(Arc::clone(&scope.context))?;
    constant_binder.can_contain_nulls = true;
    for (name, expr) in execute.named_values.iter_mut() {
        let is_literal = expr.expression_type == ExpressionType::ValueConstant;
        let bound = {
            let mut binder = ConstantBinder::new(&mut constant_binder, None, "EXECUTE statement");
            binder.bind(expr, true)?
        };
        let data = if is_literal && let Some(value) = bound.as_constant() {
            let return_type = if bound.return_type.id() == LogicalTypeId::Varchar
                && crate::expression_binder::collation(&bound.return_type).is_none()
            {
                LogicalType::STRING_LITERAL
            } else if bound.return_type.is_integral() {
                LogicalType::integer_literal(value.clone())
            } else {
                value.logical_type().clone()
            };
            BoundParameterData {
                value: value.clone(),
                return_type,
            }
        } else {
            let value = scope.context.evaluator.evaluate_scalar(&bound)?;
            BoundParameterData {
                return_type: value.logical_type().clone(),
                value,
            }
        };
        values.insert(name.to_owned(), data);
    }
    let planner = Planner::new(prepared.binding_context(Arc::clone(&scope.context)));
    let (rebound, plan) =
        planner.prepare_with_values_and_binds(&prepared, values, scope.binder.lend_kept_binds())?;
    scope.binder.keep_binds(&rebound.kept_binds);
    let parameter_count = execute.named_values.len();
    scope.with_properties(|properties| {
        *properties = rebound.properties.clone();
        properties.parameter_count = parameter_count;
    });
    let names = rebound.names.clone();
    let types = rebound.types.clone();
    let plan = LogicalOperator::new(LogicalKind::Execute {
        prepared: Arc::new(rebound),
    })
    .with_children(vec![plan]);
    Ok(BoundStatement::new(plan, names, types))
}
