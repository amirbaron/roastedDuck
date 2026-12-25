//! The rows of a statement for Python: `RelationResult`, and what the DB-API reads.

pub mod relation;

use crate::connection::check_signals;
use crate::engine::connection::repeat;
use crate::engine::result::{Format, StatementResult};
use crate::error::{Failure, Result, invalid_input};
use crate::python::text;
use crate::sqltype::PySqlType;
use crate::to_python::Reader;
use pyo3::prelude::*;
use pyo3::types::{PyList, PyTuple};
use roastedduck::DataChunk;
use roastedduck_common::{ByteString, Error};
use roastedduck_types::{LogicalType, SelectionVector, Vector};
use smallvec::SmallVec;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The chunk rows are read from one by one, and the next row of it.
struct Position {
    chunk: DataChunk,
    row: usize,
}

/// The rows of one statement on their way to Python.
///
/// The locks guard single reads and writes only: neither Python code nor the engine runs
/// under them.
pub struct ClientResult {
    result: Mutex<Option<Arc<StatementResult>>>,
    in_use: AtomicBool,
    /// The rows an `executemany` changed, which spans several results.
    changed_rows: Option<i64>,
    /// The names of rows read back from an earlier result, where the scan had to make them
    /// unique; empty for the statement's own.
    names: Vec<ByteString>,
    position: Mutex<Option<Position>>,
    /// The pandas types of the ENUM columns, by column.
    categories: Mutex<Vec<(usize, Py<PyAny>)>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn result_closed() -> Failure {
    invalid_input("result closed")
}

/// Pins the result for one call of the relational surface and refuses a second call that
/// overlaps it. The DB-API is serialized by the connection's call lock instead.
#[derive(Debug)]
pub struct Use<'a> {
    result: &'a ClientResult,
    /// Held for the call, so that a close from another call cannot free the rows under this one.
    pub pinned: Arc<StatementResult>,
}

impl Drop for Use<'_> {
    fn drop(&mut self) {
        self.result.in_use.store(false, Ordering::SeqCst);
    }
}

impl ClientResult {
    pub fn new(result: Arc<StatementResult>) -> Self {
        Self::with_names(result, Vec::new())
    }

    pub fn with_names(result: Arc<StatementResult>, names: Vec<ByteString>) -> Self {
        Self {
            result: Mutex::new(Some(result)),
            in_use: AtomicBool::new(false),
            changed_rows: None,
            names,
            position: Mutex::default(),
            categories: Mutex::default(),
        }
    }

    /// Reports the rows an `executemany` changed instead of those of its last statement.
    #[must_use]
    pub fn with_changed_rows(mut self, rows: i64) -> Self {
        self.changed_rows = Some(rows);
        self
    }

    pub fn pin(&self) -> Result<Use<'_>> {
        if self.in_use.swap(true, Ordering::SeqCst) {
            return Err(crate::engine::connection::in_use(
                "result is busy with another call; it refuses instead of waiting, so read one result from one thread at a time",
            )
            .into());
        }
        let Some(pinned) = self.engine_result() else {
            self.in_use.store(false, Ordering::SeqCst);
            return Err(invalid_input("The result is closed"));
        };
        Ok(Use { result: self, pinned })
    }

    pub fn engine_result(&self) -> Option<Arc<StatementResult>> {
        lock(&self.result).clone()
    }

    pub fn open(&self) -> Result<Arc<StatementResult>> {
        self.engine_result().ok_or_else(result_closed)
    }

    /// Whether the names are not the statement's own.
    pub fn renames(&self) -> bool {
        !self.names.is_empty()
    }

    pub fn names(&self) -> Result<Vec<ByteString>> {
        if self.names.is_empty() {
            Ok(self.open()?.metadata()?.names.clone())
        } else {
            Ok(self.names.clone())
        }
    }

    pub fn types(&self) -> Result<Vec<LogicalType>> {
        Ok(self.open()?.metadata()?.types.clone())
    }

    pub fn rowcount(&self) -> Result<i64> {
        match (self.changed_rows, self.engine_result()) {
            (Some(rows), _) => Ok(rows),
            (None, Some(result)) => result.changed_rows(),
            (None, None) => Ok(-1),
        }
    }

    fn take_position(&self) -> Option<Position> {
        lock(&self.position).take()
    }

    /// The next chunk of rows, without the GIL.
    pub fn next_chunk(py: Python<'_>, result: &StatementResult) -> Result<Option<DataChunk>> {
        if result.format() != Format::Chunks {
            return Err(Error::internal("Rows fetched from a result submitted in the Arrow format").into());
        }
        py.detach(|| result.fetch_chunk(&check_signals))
    }

    /// The rows read next one by one: the rest of the current chunk, or the next one. A caller
    /// puts them back if it leaves some.
    fn next_rows(&self, py: Python<'_>, result: &StatementResult) -> Result<Option<Position>> {
        // An interrupt or a failure is reported once the rows of the current chunk run out:
        // asking the engine at every row costs more than the row.
        if let Some(position) = self.take_position()
            && position.row < position.chunk.len()
        {
            return Ok(Some(position));
        }
        let chunk = Self::next_chunk(py, result)?.filter(|chunk| !chunk.is_empty());
        Ok(chunk.map(|chunk| Position { chunk, row: 0 }))
    }

    fn put_back(&self, position: Position) {
        let replaced = lock(&self.position).replace(position);
        drop(replaced);
    }

    /// The next `count` rows as tuples, fewer at the end.
    fn read_rows<'py>(&self, py: Python<'py>, count: usize) -> Result<Vec<Bound<'py, PyTuple>>> {
        let mut rows = Vec::new();
        while rows.len() < count {
            let result = self.open()?;
            let Some(mut position) = self.next_rows(py, &result)? else {
                break;
            };
            let reader = Reader::new(py, &result.client_properties().time_zone);
            let (chunk, start) = (&position.chunk, position.row);
            let end = chunk.len().min(start.saturating_add(count - rows.len()));
            tuples(&reader, chunk, start..end, &mut rows)
                // The error of the first row that has one, not of the first column.
                .or_else(|failure| {
                    for row in start..end {
                        tuple(&reader, chunk, row)?;
                    }
                    Err(failure)
                })
                .map_err(|failure| self.end_with(py, failure))?;
            position.row = end;
            self.put_back(position);
        }
        Ok(rows)
    }

    pub fn fetch_one<'py>(&self, py: Python<'py>) -> Result<Option<Bound<'py, PyTuple>>> {
        let result = self.open()?;
        let Some(mut position) = self.next_rows(py, &result)? else {
            return Ok(None);
        };
        let reader = Reader::new(py, &result.client_properties().time_zone);
        let row =
            tuple(&reader, &position.chunk, position.row).map_err(|failure| self.end_with(py, failure))?;
        position.row += 1;
        self.put_back(position);
        Ok(Some(row))
    }

    pub fn fetch_many<'py>(&self, py: Python<'py>, size: u64) -> Result<Bound<'py, PyList>> {
        if size == 0 {
            return Ok(PyList::empty(py));
        }
        let rows = self.read_rows(py, usize::try_from(size).unwrap_or(usize::MAX))?;
        Ok(PyList::new(py, rows)?)
    }

    pub fn fetch_all<'py>(&self, py: Python<'py>) -> Result<Bound<'py, PyList>> {
        self.fetch_many(py, u64::MAX)
    }

    /// The rows of the current chunk that were not read, which the bulk fetches start with.
    pub fn take_buffered_rows(&self) -> Option<DataChunk> {
        let Position { chunk, row } = self.take_position()?;
        if row >= chunk.len() {
            return None;
        }
        let rest: Vec<u32> = (row as u32..chunk.len() as u32).collect();
        let count = rest.len();
        let columns = Vector::slice_all(chunk.columns(), &SelectionVector::new(rest));
        Some(DataChunk::new(columns, count))
    }

    /// Every row the result still holds; it is empty afterwards.
    pub fn take_rows(&self, py: Python<'_>) -> Result<Vec<DataChunk>> {
        let result = self.open()?;
        let mut rows: Vec<_> = self.take_buffered_rows().into_iter().collect();
        rows.extend(py.detach(|| result.take_chunks(&check_signals))?);
        Ok(rows)
    }

    /// Ends the result after an error from converting its rows, so that the connection is free
    /// and every later fetch raises the error again.
    pub fn end_with(&self, py: Python<'_>, failure: Failure) -> Failure {
        let kept = match &failure {
            // Raising an exception hands it to the caller, so later fetches raise its text.
            Failure::Python(_) => invalid_input(failure.message(py)),
            Failure::Engine(_) => repeat(&failure),
        };
        let position = self.take_position();
        drop(position);
        if let Some(result) = self.engine_result() {
            py.detach(|| result.close_with_failure(kept));
        }
        failure
    }

    pub fn close(&self, py: Python<'_>) {
        let (result, position) = (lock(&self.result).take(), self.take_position());
        drop(position);
        // Ending the query waits for its tasks, and one inside a Python function needs the GIL.
        py.detach(|| {
            if let Some(result) = result {
                result.close();
            }
        });
    }

    /// Runs the statement to its end without reading its rows, then closes the result.
    pub fn complete(&self, py: Python<'_>) -> Result<()> {
        let Some(result) = self.engine_result() else {
            return Ok(());
        };
        let position = self.take_position();
        drop(position);
        py.detach(|| -> Result<()> {
            if let Format::Arrow(_) = result.format() {
                while result.fetch_array(&check_signals)?.is_some() {}
            } else {
                while result.fetch_chunk(&check_signals)?.is_some() {}
            }
            Ok(())
        })?;
        self.close(py);
        Ok(())
    }

    pub fn has_writes_to_run(&self, py: Python<'_>) -> bool {
        self.engine_result()
            .is_some_and(|result| py.detach(|| result.has_writes_to_run()))
    }

    pub fn description<'py>(&self, py: Python<'py>) -> Result<Bound<'py, PyList>> {
        describe(py, &self.names()?, &self.types()?)
    }

    /// The pandas type of an ENUM column, made when the column is first converted.
    pub fn category<'py>(
        &self,
        py: Python<'py>,
        column: usize,
        make: impl FnOnce() -> Result<Bound<'py, PyAny>>,
    ) -> Result<Bound<'py, PyAny>> {
        let known = lock(&self.categories)
            .iter()
            .find(|(index, _)| *index == column)
            .map(|(_, class)| class.clone_ref(py));
        if let Some(known) = known {
            return Ok(known.into_bound(py));
        }
        let made = make()?;
        lock(&self.categories).push((column, made.clone().unbind()));
        Ok(made)
    }

    /// Hands the engine's result over to an Arrow stream, which owns it from then on.
    pub fn release_engine_result(&self) -> Result<Arc<StatementResult>> {
        let position = self.take_position();
        drop(position);
        let result = lock(&self.result).take();
        result.ok_or_else(|| invalid_input("There is no query result"))
    }
}

impl Drop for ClientResult {
    fn drop(&mut self) {
        // Dropped wherever its last owner is; `close` of the engine's result lets go of the GIL.
        if let Some(result) = lock(&self.result).take() {
            result.close();
        }
    }
}

/// Appends the given rows of a chunk, converted column by column.
fn tuples<'py>(
    reader: &Reader<'_, 'py>,
    chunk: &DataChunk,
    range: Range<usize>,
    rows: &mut Vec<Bound<'py, PyTuple>>,
) -> Result<()> {
    let mut columns = Vec::with_capacity(chunk.column_count());
    for column in chunk.columns() {
        columns.push(reader.rows(column, range.start, range.end)?.into_iter());
    }
    for _ in range {
        let row = columns.iter_mut().map(std::iter::Iterator::next);
        rows.push(PyTuple::new(reader.py(), row)?);
    }
    Ok(())
}

fn tuple<'py>(reader: &Reader<'_, 'py>, chunk: &DataChunk, row: usize) -> Result<Bound<'py, PyTuple>> {
    let mut values = SmallVec::<[_; 8]>::new();
    for column in chunk.columns() {
        values.push(reader.row(column, row)?);
    }
    Ok(PyTuple::new(reader.py(), values)?)
}

/// The DB-API's description: a name and a type per column, and five fields nothing fills.
pub fn describe<'py>(
    py: Python<'py>,
    names: &[ByteString],
    types: &[LogicalType],
) -> Result<Bound<'py, PyList>> {
    let description = PyList::empty(py);
    for (name, kind) in names.iter().zip(types) {
        let none = || py.None();
        description.append((
            text(py, name)?,
            PySqlType(kind.clone()),
            none(),
            none(),
            none(),
            none(),
            none(),
        ))?;
    }
    Ok(description)
}

/// The column names with the repeated ones numbered, as a dict or a data frame needs them.
pub fn unique_names(names: &[ByteString]) -> Vec<ByteString> {
    let mut names = names.to_vec();
    roastedduck_planner::deduplicate_columns(&mut names);
    names
}

/// The result of the DB-API's `execute()`. The rows are gone once a fetch, `complete()` or
/// `abort()` used them up; what describes them stays.
pub struct DbapiResult {
    result: Mutex<Option<Arc<ClientResult>>>,
    names: Vec<ByteString>,
    types: Vec<LogicalType>,
    changed_rows: i64,
}

impl DbapiResult {
    pub fn new(result: ClientResult) -> Result<Self> {
        Ok(Self {
            names: result.names()?,
            types: result.types()?,
            changed_rows: result.rowcount()?,
            result: Mutex::new(Some(Arc::new(result))),
        })
    }

    pub fn description<'py>(&self, py: Python<'py>) -> Result<Bound<'py, PyList>> {
        describe(py, &self.names, &self.types)
    }

    pub fn rowcount(&self) -> i64 {
        self.changed_rows
    }

    pub fn result(&self) -> Option<Arc<ClientResult>> {
        lock(&self.result).clone()
    }

    /// Runs a fetch that uses up every row, unless they are used up already. A fetch that fails
    /// leaves the result, which raises the error again.
    pub fn consume<T>(&self, fetch: impl FnOnce(&ClientResult) -> Result<T>) -> Result<Option<T>> {
        let Some(result) = self.result() else {
            return Ok(None);
        };
        let rows = fetch(&result)?;
        self.forget();
        Ok(Some(rows))
    }

    fn forget(&self) {
        let result = lock(&self.result).take();
        drop(result);
    }

    pub fn complete(&self, py: Python<'_>) -> Result<()> {
        self.consume(|result| result.complete(py)).map(|_| ())
    }

    pub fn abort(&self, py: Python<'_>) {
        let result = lock(&self.result).take();
        if let Some(result) = result {
            result.close(py);
        }
    }

    /// Makes way for the next statement: one that may write runs to its end, so that its effects
    /// are not lost, and one that reads is cancelled.
    pub fn supersede(&self, py: Python<'_>) -> Result<()> {
        let result = lock(&self.result).take();
        let Some(result) = result else {
            return Ok(());
        };
        if result.has_writes_to_run(py) {
            result.complete(py)
        } else {
            result.close(py);
            Ok(())
        }
    }

    /// Every row the result still holds; None when they were used up already. The result is read
    /// out even when this fails: the statement ran to its end or was ended.
    pub fn take_rows(&self, py: Python<'_>) -> Result<Option<TakenRows>> {
        let result = lock(&self.result).take();
        let Some(result) = result else {
            return Ok(None);
        };
        Ok(Some(TakenRows {
            names: result.names()?,
            types: result.types()?,
            rows: result.take_rows(py)?,
        }))
    }
}

/// The rows of a result that was read out, with its columns.
pub struct TakenRows {
    pub rows: Vec<DataChunk>,
    pub names: Vec<ByteString>,
    pub types: Vec<LogicalType>,
}

impl std::fmt::Debug for ClientResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientResult").finish_non_exhaustive()
    }
}
