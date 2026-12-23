//! `_translate_predicate`: which filters the optimizer offers a scan of given columns, and what each
//! becomes. It is how the package and its tests see the translation without a source.

use super::predicate::{PredicateColumns, translate as translate_filter};
use super::source::{resolve, take_schema};
use crate::connection::PyConnection;
use crate::engine::connection::{CallbackScope, ConnectionState, ResolvedTables};
use crate::engine::sources::random_token;
use crate::engine::tables::function_call;
use crate::error::{Result, invalid_input};
use crate::function::Arguments;
use crate::gil;
use crate::python::text;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};
use roastedduck_ast::visit::{VisitorMut, walk_expression};
use roastedduck_ast::{ParsedExpression, ParsedExpressionKind, SqlStatement, SqlStatementKind};
use roastedduck_common::Error;
use roastedduck_function::{FunctionData, TableFunction, TableFunctionBindInput, TableFunctionBindOutput};
use roastedduck_planner::expression::Expression;
use roastedduck_planner::operator::COLUMN_IDENTIFIER_ROW_ID;
use roastedduck_types::LogicalType;
use std::any::Any;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

const FUNCTION: &str = "python_predicate_probe";
/// How the probed table's name starts. Not as in the source registry, which would look it up there.
const TABLE_PREFIX: &str = "__duckdb_predicate_probe_";

struct Offered {
    text: String,
    node: Option<Py<PyAny>>,
}

/// A table of the given columns without rows, which records the filters it is offered.
struct Probe {
    names: Vec<roastedduck_common::ByteString>,
    types: Vec<LogicalType>,
    columns: PredicateColumns,
    state: Arc<ConnectionState>,
    seen: Mutex<HashSet<String>>,
    offered: Mutex<Vec<Offered>>,
}

struct ProbeData(Arc<Probe>);

impl std::fmt::Debug for ProbeData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProbeData").finish_non_exhaustive()
    }
}

impl FunctionData for ProbeData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

pub fn function() -> TableFunction {
    let mut function = TableFunction::new(FUNCTION, Vec::new())
        .with_bind(bind)
        .with_scan(|_, _, _, _| Ok(false));
    function.projection_pushdown = true;
    function.projected_output = true;
    // A table has row ids, which no translation knows.
    function.get_virtual_columns = Some(Arc::new(|_| {
        vec![(COLUMN_IDENTIFIER_ROW_ID, "rowid".into(), LogicalType::BIGINT)]
    }));
    function.pushdown_complex_filter = Some(Arc::new(|data, column_ids, filters| {
        let probe = data
            .as_any()
            .downcast_ref::<ProbeData>()
            .ok_or_else(|| Error::internal("python_predicate_probe without its bind data"))?;
        let filters = filters
            .downcast_ref::<Vec<Expression>>()
            .ok_or_else(|| Error::internal("python_predicate_probe offered something else than filters"))?;
        probe.0.record(column_ids, filters)?;
        Ok(None)
    }));
    function
}

fn bind(input: &TableFunctionBindInput<'_>) -> Result<TableFunctionBindOutput, Error> {
    let probe = input
        .bind_info
        .and_then(|info| info.downcast_ref::<Arc<Probe>>())
        .ok_or_else(|| Error::binder("python_predicate_probe is only for the client's own use"))?;
    Ok(TableFunctionBindOutput {
        return_types: probe.types.clone(),
        names: probe.names.clone(),
        bind_data: Some(Arc::new(ProbeData(Arc::clone(probe)))),
    })
}

impl Probe {
    fn record(&self, column_ids: &[u64], filters: &[Expression]) -> Result<(), Error> {
        gil::enter(Some(&self.state), |py| {
            for filter in filters {
                let text = filter.to_string();
                // Later passes offer the filters again that stayed above the scan.
                if !lock(&self.seen).insert(text.clone()) {
                    continue;
                }
                let node = translate_filter(py, filter, &self.columns, column_ids)?.map(Bound::unbind);
                lock(&self.offered).push(Offered { text, node });
            }
            Ok(())
        })
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn translate<'py>(call: &Arguments<'_, 'py>) -> Result<Bound<'py, PyList>> {
    let py = call.py;
    let connection = call.instance::<PyConnection>(0)?;
    let predicate = call.text(1)?;
    let select = call.text_or(4, "*")?;
    let session = connection.get().open_session()?;
    session.state().check_free()?;

    let (names, types, columns) = {
        // What the arguments run must not use the connection.
        let scope = CallbackScope::new(session.state());
        match (call.some(2), call.some(3)) {
            (None, Some(schema)) => {
                let capsule = schema.call_method0("__arrow_c_schema__")?;
                let schema = roastedduck_arrow::ffi::ArrowSchemaWrapper {
                    arrow_schema: take_schema(&capsule, "the Arrow schema")?,
                };
                let table = resolve(&schema.arrow_schema)?;
                let types = table.types().to_vec();
                let columns = PredicateColumns::of_schema(&schema.arrow_schema, &types);
                (table.names().to_vec(), types, columns)
            }
            (Some(columns), None) => {
                let mut names = Vec::new();
                let mut texts = Vec::new();
                for (name, kind) in columns.cast::<PyDict>()?.iter() {
                    names.push(name.extract::<String>()?.into());
                    texts.push(kind.str()?.extract::<String>()?);
                }
                drop(scope);
                let types = texts
                    .iter()
                    .map(|kind| session.parse_type_name(kind))
                    .collect::<Result<Vec<_>, _>>()?;
                let columns = PredicateColumns::new(&names, &types);
                (names, types, columns)
            }
            _ => return Err(invalid_input("Give either the columns or an Arrow schema")),
        }
    };
    if names.is_empty() {
        return Err(invalid_input("A predicate needs at least one column"));
    }

    let probe = Arc::new(Probe {
        names,
        types,
        columns,
        state: Arc::clone(session.state()),
        seen: Mutex::default(),
        offered: Mutex::default(),
    });
    let table = function_call(FUNCTION, Vec::new(), Arc::new(Arc::clone(&probe)));
    let name = format!("{TABLE_PREFIX}{}", random_token());
    let sql = format!("SELECT {select} FROM {name} WHERE {predicate}");
    py.detach(|| {
        let mut statements =
            session.with(|connection| connection.extract_statements_bytes(sql.as_bytes()))?;
        let statement = statements.pop().filter(|_| statements.is_empty());
        let Some(statement) = statement else {
            return Err(invalid_input("The predicate must be one expression"));
        };
        if has_subquery(&statement) {
            return Err(invalid_input(
                "The predicate must not change the shape of the plan",
            ));
        }
        // Planned as a prepared statement, so that a parameter needs no value.
        session.plan_with_tables(statement, ResolvedTables::from([(name.into(), table)]))?;
        Ok(())
    })?;

    let entries = PyList::empty(py);
    for offered in std::mem::take(&mut *lock(&probe.offered)) {
        entries.append((text(py, offered.text.as_bytes())?, offered.node))?;
    }
    Ok(entries)
}

fn has_subquery(statement: &SqlStatement) -> bool {
    struct Find(bool);
    impl VisitorMut for Find {
        fn visit_expression(&mut self, expression: &mut ParsedExpression) {
            self.0 |= matches!(expression.kind, ParsedExpressionKind::Subquery(_));
            walk_expression(self, expression);
        }
    }
    let SqlStatementKind::Select(select) = &statement.kind else {
        return false;
    };
    let mut find = Find(false);
    find.visit_query_node(&mut select.node.clone());
    find.0
}
