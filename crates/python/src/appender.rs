//! `Appender`: rows buffered in the client and applied with one statement per flush.

mod table;

use crate::class::{self, opaque_class};
use crate::connection::{PyConnection, check_signals, parameter_value};
use crate::engine::connection::{ResolvedTables, Session};
use crate::error::{Failure, Result, invalid_input};
use crate::from_python::numpy_scalar::{self, Plain};
use crate::function::{Arguments, Nothing, Target, native_functions};
use crate::python;
use crate::rows::{Rejected, Rows, cast_to_column};
use crate::seam::inline::select_all;
use crate::sqltype;
use pyo3::exceptions::PyResourceWarning;
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList, PyString};
use roastedduck::{SqlStatement, StatementReturnType};
use roastedduck_ast::{
    ColumnDataRef, CommonTableExpressionInfo, CommonTableExpressionMap, CteMaterialize, QueryNode,
    SqlStatementKind, TableRefKind,
};
use roastedduck_common::{ByteString, Error, ErrorKind};
use roastedduck_function::cast::CastFunctionSet;
use roastedduck_parser::build;
use roastedduck_types::{LogicalType, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

const BUFFER: &str = "appender_buffer";
/// The rows a statement of the appender reads: what its source makes of the buffer.
const SOURCE: &str = "appender_data";
const DEFAULT_SOURCE: &str = "SELECT * FROM appender_buffer";

const BROKEN: &str = "a write into the appender's buffer failed, so it holds an unknown part of its rows; call clear() before using it again";

const BUSY: &str =
    "appender is busy with another call; it refuses instead of waiting, so give each thread its own appender";

type Connection<'py> = Bound<'py, PyConnection>;

struct State {
    /// Without its buffer, which every flush gives it.
    statement: SqlStatement,
    /// The Python objects the statement reads, found when it was made.
    tables: ResolvedTables,
    rows: Rows,
    /// Whether a write into the buffer of the rows failed.
    broken: bool,
}

#[pyclass(module = "_duckdb", name = "Appender", frozen, weakref)]
pub struct Appender {
    connection: Py<PyConnection>,
    names: Vec<ByteString>,
    busy: AtomicBool,
    /// Held only by the call that is not refused as busy.
    state: Mutex<Option<State>>,
    buffered: AtomicUsize,
}

/// The exclusive use of an appender, refused instead of waited for.
struct Claim<'a>(&'a Appender);

impl<'a> Claim<'a> {
    fn try_new(appender: &'a Appender) -> Option<Self> {
        (!appender.busy.swap(true, Ordering::SeqCst)).then_some(Self(appender))
    }

    fn new(appender: &'a Appender) -> Result<Self> {
        Self::try_new(appender).ok_or_else(|| Error::new(ErrorKind::ResourceInUse, BUSY).into())
    }

    fn state(&self) -> MutexGuard<'a, Option<State>> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::SeqCst);
    }
}

opaque_class!(Appender, "Appender");

/// The single statement of a text, which has no parameters.
fn parse_one(session: &Arc<Session>, text: &str, what: &str) -> Result<SqlStatement> {
    let mut statements = session.with(|connection| connection.parse_query(text.as_bytes()))?;
    let count = statements.len();
    match statements.pop() {
        Some(statement) if count == 1 => {
            if statement.named_param_map.is_empty() {
                return Ok(statement);
            }
            Err(invalid_input(format!(
                "an appender's {what} cannot hold a parameter: a flush has no value to bind to it"
            )))
        }
        _ => Err(invalid_input(format!(
            "an appender's {what} is exactly one statement, not {count}"
        ))),
    }
}

fn kind_name(statement: &SqlStatement) -> String {
    crate::connection::type_name(statement.statement_type()).to_uppercase()
}

fn expressions_of(statement: &mut SqlStatement) -> Option<&mut CommonTableExpressionMap> {
    match &mut statement.kind {
        SqlStatementKind::Insert(insert) => Some(&mut insert.cte_map),
        SqlStatementKind::Update(update) => Some(&mut update.cte_map),
        SqlStatementKind::Delete(delete) => Some(&mut delete.cte_map),
        SqlStatementKind::MergeInto(merge) => Some(&mut merge.cte_map),
        _ => None,
    }
}

fn expression(query: Box<QueryNode>, materialized: CteMaterialize) -> CommonTableExpressionInfo {
    CommonTableExpressionInfo {
        aliases: Vec::new(),
        query_node: query,
        materialized,
        key_targets: Vec::new(),
        payload_aggregates: Vec::new(),
        is_trigger_generated: false,
    }
}

/// The statement with the buffer and the source in front of its own common table expressions.
fn flush_statement(session: &Arc<Session>, source: &str, dml: &str) -> Result<SqlStatement> {
    let mut statement = parse_one(session, dml, "DML")?;
    let kind = kind_name(&statement);
    let Some(expressions) = expressions_of(&mut statement) else {
        return Err(invalid_input(format!(
            "an appender's DML is one INSERT, UPDATE, DELETE or MERGE INTO statement, not {kind}"
        )));
    };
    for name in [BUFFER, SOURCE] {
        if expressions.map.contains_key(name.as_bytes()) {
            return Err(invalid_input(format!(
                "the DML defines a CTE named {name}, a name the appender reserves"
            )));
        }
    }
    let source = parse_one(session, source, "source")?;
    let kind = kind_name(&source);
    let SqlStatementKind::Select(source) = source.kind else {
        return Err(invalid_input(format!(
            "an appender's source is a query, not {kind}"
        )));
    };
    // One reads only those defined before it. The buffer's query is put in with each batch of rows.
    let placeholder = select_all(build::table_ref(TableRefKind::Empty)).node;
    let mut ordered = CommonTableExpressionMap::default();
    ordered.map.insert(
        BUFFER,
        expression(placeholder, CteMaterialize::CteMaterializeNever),
    );
    ordered.map.insert(
        SOURCE,
        expression(source.node, CteMaterialize::CteMaterializeDefault),
    );
    for (name, info) in std::mem::take(&mut expressions.map) {
        ordered.map.insert(name, info);
    }
    *expressions = ordered;
    Ok(statement)
}

impl State {
    fn refuse_broken(&self) -> Result<()> {
        if self.broken {
            return Err(invalid_input(BROKEN));
        }
        Ok(())
    }

    /// The statement reading the rows gathered so far.
    fn statement(&mut self, names: &[ByteString]) -> Result<SqlStatement> {
        let rows = self.rows.collection().inspect_err(|_| self.broken = true)?;
        let mut buffer = build::table_ref(TableRefKind::ColumnData(ColumnDataRef {
            expected_names: names.to_vec(),
            collection: Some(Box::new(rows)),
        }));
        buffer.alias = BUFFER.into();
        let mut statement = self.statement.clone();
        if let Some(expressions) = expressions_of(&mut statement)
            && let Some(info) = expressions.map.get_mut(BUFFER.as_bytes())
        {
            info.query_node = select_all(buffer).node;
        }
        Ok(statement)
    }
}

/// Refused before anything else is looked up, so that the refusal does not depend on what was,
/// and again before the bind: converting a name or a type can run Python code that aborts the
/// transaction.
fn refuse_in_aborted_transaction(py: Python<'_>, session: &Session) -> Result<()> {
    py.detach(|| session.with(|connection| connection.run_in_transaction(true, |_| Ok(()))))?;
    Ok(())
}

/// Checked again once Python code ran, which can close the connection.
fn refuse_closed(connection: &PyConnection) -> Result<()> {
    connection.session_while_busy().map(|_| ())
}

fn create<'py>(
    connection: &Connection<'py>,
    session: &Arc<Session>,
    columns: Vec<(ByteString, LogicalType)>,
    source: &str,
    dml: &str,
) -> Result<Bound<'py, Appender>> {
    let py = connection.py();
    refuse_in_aborted_transaction(py, session)?;
    let (names, types): (Vec<_>, Vec<_>) = columns.into_iter().unzip();
    let state = py.detach(|| -> Result<State> {
        let mut state = State {
            statement: flush_statement(session, source, dml)?,
            tables: ResolvedTables::new(),
            rows: session.with(|connection| Rows::new(connection, types))?,
            broken: false,
        };
        let (signature, tables) = session.bind(state.statement(&names)?, None)?;
        if signature.properties.return_type == StatementReturnType::QueryResult {
            return Err(invalid_input(
                "an appender's DML cannot return rows: a flush has nowhere to put them",
            ));
        }
        state.tables = tables;
        Ok(state)
    })?;
    Ok(Bound::new(
        py,
        Appender {
            connection: connection.clone().unbind(),
            names,
            busy: AtomicBool::new(false),
            state: Mutex::new(Some(state)),
            buffered: AtomicUsize::new(0),
        },
    )?)
}

/// The names in a list. Converting one can run Python code that changes the list, so they come
/// from one copy of it.
fn listed_names(list: Option<Bound<'_, PyList>>) -> Result<Option<Vec<String>>> {
    list.map(|list| {
        let items: Vec<_> = list.iter().collect();
        items.iter().map(python::to_text).collect()
    })
    .transpose()
}

pub fn appender<'py>(
    connection: &Connection<'py>,
    call: &Arguments<'_, 'py>,
) -> Result<Bound<'py, Appender>> {
    let py = call.py;
    let table = call.text(0)?;
    let columns = call.optional_list(1)?;
    let action = call.text_or(2, "insert")?;
    let key = call.optional_list(3)?;
    let session = connection.get().session()?;
    refuse_in_aborted_transaction(py, &session)?;
    let columns = listed_names(columns)?;
    let key = listed_names(key)?;
    refuse_closed(connection.get())?;
    let plan = table::plan(py, &session, &table, columns.as_deref(), &action, key.as_deref())?;
    create(
        connection,
        &session,
        plan.columns,
        DEFAULT_SOURCE,
        &String::from_utf8_lossy(&plan.statement),
    )
}

pub fn query_appender<'py>(
    connection: &Connection<'py>,
    call: &Arguments<'_, 'py>,
) -> Result<Bound<'py, Appender>> {
    let dml = call.text(0)?;
    let columns = call.dict(1)?.ok_or_else(|| call.mismatch())?;
    let source = call.optional_text(2)?;
    let session = connection.get().session()?;
    refuse_in_aborted_transaction(call.py, &session)?;
    let columns = declared_columns(&columns, &session)?;
    refuse_closed(connection.get())?;
    create(
        connection,
        &session,
        columns,
        source.as_deref().unwrap_or(DEFAULT_SOURCE),
        &dml,
    )
}

fn declared_columns(
    columns: &Bound<'_, PyDict>,
    session: &Arc<Session>,
) -> Result<Vec<(ByteString, LogicalType)>> {
    // Converting a name or a type can run Python code that changes the dict.
    let declared: Vec<_> = columns.iter().collect();
    if declared.is_empty() {
        return Err(invalid_input(
            "columns declares no column; an appender buffers at least one",
        ));
    }
    let mut names: Vec<ByteString> = Vec::new();
    for (name, _) in &declared {
        let name = python::to_text(name)?;
        if name.is_empty() {
            return Err(invalid_input(
                "columns has an empty column name; every buffer column needs a name",
            ));
        }
        // The bind finds a repeat only when something reads the buffer.
        if names.iter().any(|known| known.eq_ignore_ascii_case(&name)) {
            return Err(Error::binder(format!(
                "columns has the duplicate column name \"{name}\"; names are compared ignoring case"
            ))
            .into());
        }
        names.push(name.into());
    }
    let mut result = Vec::new();
    for (name, (_, kind)) in names.into_iter().zip(&declared) {
        let kind = sqltype::resolve(kind, Some(session))?;
        if kind == LogicalType::SQLNULL {
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "column {name} cannot have the type NULL, which holds no values"
            ))
            .into());
        }
        result.push((name, kind));
    }
    Ok(result)
}

/// The value as `executemany()` would convert a parameter, with a NumPy scalar read as the Python
/// value it stands for.
fn convert(object: &Bound<'_, PyAny>) -> Result<Value> {
    match numpy_scalar::plain(object)? {
        Plain::Object(plain) => parameter_value(&plain),
        Plain::Nanoseconds(nanoseconds) => Ok(Value::timestamp_ns(nanoseconds)),
    }
}

impl Appender {
    /// The connection, also while it works: a row is converted without it.
    fn session(&self) -> Result<Arc<Session>> {
        self.connection.get().session_while_busy()
    }

    fn push(&self, state: &mut State, values: &[Bound<'_, PyAny>], casts: &CastFunctionSet) -> Result<()> {
        let width = state.rows.types().len();
        if values.len() != width {
            return Err(invalid_input(format!(
                "a row of this appender holds {width} values, one per column, not {}",
                values.len()
            )));
        }
        let mut converted = Vec::with_capacity(width);
        for (value, kind) in values.iter().zip(state.rows.types()) {
            converted.push(cast_to_column(convert(value)?, kind, casts)?);
        }
        let pushed = state.rows.push(|columns, row| {
            columns
                .iter_mut()
                .zip(&converted)
                .try_for_each(|(column, value)| column.set_value(row, value))
        });
        match pushed {
            Ok(()) => {}
            Err(Rejected::Row(error)) => return Err(error.into()),
            Err(Rejected::Buffer(error)) => {
                state.broken = true;
                return Err(error.into());
            }
        }
        self.buffered.store(state.rows.len(), Ordering::Relaxed);
        Ok(())
    }

    fn append_row(&self, values: &[Bound<'_, PyAny>]) -> Result<()> {
        let claim = Claim::new(self)?;
        let casts = self.session()?.casts();
        match &mut *claim.state() {
            Some(state) => {
                state.refuse_broken()?;
                self.push(state, values, &casts)
            }
            None => Ok(()),
        }
    }

    fn append_rows(&self, rows: &Bound<'_, PyAny>) -> Result<()> {
        let claim = Claim::new(self)?;
        let casts = self.session()?.casts();
        let mut state = claim.state();
        let Some(state) = &mut *state else {
            return Ok(());
        };
        state.refuse_broken()?;
        for row in rows.try_iter()? {
            let row = row?;
            refuse_closed(self.connection.get())?;
            // These are iterable too, and would split into characters, bytes or keys.
            // SAFETY: a borrowed object and the attached thread.
            if row.is_instance_of::<PyString>()
                || row.is_instance_of::<PyBytes>()
                || row.is_instance_of::<PyDict>()
                || unsafe { ffi::PySequence_Check(row.as_ptr()) } == 0
            {
                return Err(invalid_input(format!(
                    "append_rows takes rows as sequences of values, not a {}",
                    crate::function::type_name(&row)
                )));
            }
            let count = row.len()?;
            let width = state.rows.types().len();
            if count != width {
                return Err(invalid_input(format!(
                    "a row of this appender holds {width} values, one per column, not {count}"
                )));
            }
            let mut values = Vec::with_capacity(count);
            for index in 0..count {
                // SAFETY: a sequence, as checked above.
                values.push(unsafe {
                    Bound::from_owned_ptr_or_err(
                        row.py(),
                        ffi::PySequence_GetItem(row.as_ptr(), index as ffi::Py_ssize_t),
                    )?
                });
            }
            self.push(state, &values, &casts)?;
        }
        Ok(())
    }

    fn flush(&self, py: Python<'_>) -> Result<()> {
        let claim = Claim::new(self)?;
        let session = self.session()?;
        let mut state = claim.state();
        let Some(state) = &mut *state else {
            return Ok(());
        };
        state.refuse_broken()?;
        if state.rows.len() == 0 {
            return Ok(());
        }
        let statement = py.detach(|| state.statement(&self.names))?;
        let signalled = AtomicBool::new(false);
        let outcome = py.detach(|| {
            session.run_with_tables(statement, state.tables.clone(), &|| {
                check_signals().inspect_err(|_| signalled.store(true, Ordering::Relaxed))
            })
        });
        // The rows of a refused or interrupted flush stay for another one.
        let kept = match &outcome {
            Err(Failure::Engine(error)) => {
                matches!(error.kind(), ErrorKind::ResourceInUse | ErrorKind::Interrupt)
            }
            Ok(()) | Err(Failure::Python(_)) => false,
        };
        if !kept && !signalled.load(Ordering::Relaxed) {
            self.drop_rows(state);
        }
        outcome
    }

    fn drop_rows(&self, state: &mut State) {
        state.rows.clear();
        state.broken = false;
        self.buffered.store(0, Ordering::Relaxed);
    }

    fn clear(&self) -> Result<()> {
        let claim = Claim::new(self)?;
        refuse_closed(self.connection.get())?;
        if let Some(state) = &mut *claim.state() {
            self.drop_rows(state);
        }
        Ok(())
    }

    /// Ends a block that raised: the rows go, and a refusal must not replace the exception.
    fn discard(&self) {
        let Some(claim) = Claim::try_new(self) else {
            return;
        };
        let mut state = claim.state();
        if self.connection.get().is_closed() {
            *state = None;
            self.buffered.store(0, Ordering::Relaxed);
        } else if let Some(state) = &mut *state {
            self.drop_rows(state);
        }
    }
}

impl Drop for Appender {
    fn drop(&mut self) {
        let rows = self.buffered.load(Ordering::Relaxed);
        if rows == 0 {
            return;
        }
        let message = format!(
            "an appender with {rows} unflushed rows was garbage collected, so they were dropped; call flush() or clear() before letting go of it"
        );
        let _ = crate::gil::enter(None, |py| {
            let pending = PyErr::take(py);
            let category = py.get_type::<PyResourceWarning>();
            let text = std::ffi::CString::new(message).unwrap_or_default();
            if let Err(error) = PyErr::warn(py, &category, &text, 1) {
                error.write_unraisable(py, None);
            }
            if let Some(pending) = pending {
                pending.restore(py);
            }
            Ok(())
        });
    }
}

impl std::fmt::Debug for Appender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Appender").finish_non_exhaustive()
    }
}

native_functions! {
    append_row = c"append_row" "(self, *args) -> None" "Buffer one row, one value per column; a numpy scalar is read as its Python value (a datetime64 finer than a microsecond as a TIMESTAMP_NS), then each value is converted as an executemany parameter would be" => |call| {
        call.this::<Appender>().append_row(&call.variadic().cloned().collect::<Vec<_>>())?;
        Ok(Nothing)
    };
    append_rows = c"append_rows" "(self, rows: object) -> None" "Buffer each row of an iterable of sequences, stopping at the first bad row and keeping the rows before it" => |call| {
        call.this::<Appender>().append_rows(&call.object(0))?;
        Ok(Nothing)
    };
    flush = c"flush" "(self) -> None" "Apply the rows buffered since the last flush with one statement on the appender's connection" => |call| {
        call.this::<Appender>().flush(call.py)?;
        Ok(Nothing)
    };
    clear = c"clear" "(self) -> None" "Drop the buffered rows" => |call| {
        call.this::<Appender>().clear()?;
        Ok(Nothing)
    };
    __enter__ = c"__enter__" "(self) -> object" "" => |call| {
        let appender = call.this::<Appender>();
        let _claim = Claim::new(appender)?;
        refuse_closed(appender.connection.get())?;
        Ok(call.this_object().clone())
    };
    __exit__ = c"__exit__" "(self, exc_type: object | None, exc: object | None, traceback: object | None) -> None" "" => |call| {
        let appender = call.this::<Appender>();
        match call.some(0) {
            None => appender.flush(call.py)?,
            Some(_) => appender.discard(),
        }
        Ok(Nothing)
    };
}

pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let class = module.py().get_type::<Appender>();
    class.method::<append_row>()?;
    class.method::<append_rows>()?;
    class.method::<flush>()?;
    class.method::<clear>()?;
    class.method::<__enter__>()?;
    class.method::<__exit__>()?;
    class::add(module, &class)
}
