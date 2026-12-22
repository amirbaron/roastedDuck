//! Scans of tables and of query results (`postgres_scanner.cpp`). A scan of a table that
//! only reads is split at the pages of the table, with a connection for each thread.
use roastedduck_catalog::Transaction;
use roastedduck_catalog::backend::BackendScan;
use roastedduck_common::{ByteString, Error, Result, byte_format};
use roastedduck_function::{
    FunctionClient, FunctionData, ParallelScanGlobal, ParallelScanLocal, ParallelTableScan,
    StatementReturnType, TableFunction,
};
use roastedduck_planner::operator::COLUMN_IDENTIFIER_ROW_ID;
use roastedduck_postgres::pool::Pool;
use roastedduck_postgres::types::{Annotation, PostgresType};
use roastedduck_postgres::{Format, Parameter};
use roastedduck_storage::table_filter::{TableFilter, TableFilterSet};
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, Value};
use std::any::Any;
use std::sync::{Arc, Mutex, PoisonError};

use super::auth::with_oauth;
use super::catalog::PgCatalog;
use super::catalog::table::PgTable;
use super::connection::{Connection, Prepared, ReadAs, lock};
use super::filter::{self, Rules};
use super::reader::{Cursor, ReadColumn};
use super::row_id::RowTables;
use super::settings::{self, QueryMode};
use super::transaction::{PgTransaction, begin};
use super::{identifier, literal};

pub(super) const DEFAULT_PAGES_PER_TASK: u64 = 1000;

/// The page behind every page that a table can have.
const LAST_PAGE: u64 = u32::MAX as u64;

#[derive(Clone, Debug)]
pub(super) struct ScanColumn {
    /// The name at the server.
    pub name: String,
    pub logical_type: LogicalType,
    pub postgres: PostgresType,
    /// Whether the server compares it as the string that DuckDB reads.
    pub is_text: bool,
}

#[derive(Clone, Debug)]
pub(super) enum Source {
    Table {
        relation: String,
        name: String,
    },
    Query {
        /// The database it is about. It is looked up again when the query runs, as a prepared
        /// statement can outlive it.
        database: ByteString,
        sql: String,
        /// Whether the columns got other names than the result has.
        renamed: bool,
    },
}

/// What a query brings beyond its text (`postgres_query`).
#[derive(Clone, Debug, Default)]
pub(super) struct QueryOptions {
    pub parameters: Vec<Parameter>,
    /// The statement that was prepared to learn the columns.
    pub prepared: Option<Arc<Prepared>>,
    /// The connection on which it runs, if not that of the transaction.
    pub pinned: Option<u64>,
    pub outside_transaction: bool,
    pub preliminary: Vec<String>,
    pub clear_cache: bool,
    /// Whether it has no result but the number of changed rows.
    pub is_command: bool,
    /// What a statement returns that does nothing else.
    pub return_type: StatementReturnType,
    /// Whether it writes to the database, if that is known.
    pub modifies_database: Option<bool>,
}

/// A scan as it was bound (`PostgresBindData`).
#[derive(Clone, Debug)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent decisions of the planner"
)]
pub(super) struct ScanData {
    pub catalog: Arc<PgCatalog>,
    pub client: Arc<FunctionClient>,
    pub source: Source,
    pub columns: Arc<[ScanColumn]>,
    pub options: QueryOptions,
    /// Whether rows come as text, or do if a column has no other format.
    text: bool,
    text_fallback: bool,
    /// Whether binary rows come from a plain query and not from a COPY.
    plain: bool,
    nan_as_null: bool,
    pages: u64,
    pages_per_task: u64,
    pub max_threads: usize,
    /// Whether the transaction has not written: only then can other connections see the same.
    pub read_only: bool,
    /// Whether all rows are read before the first one is used.
    materialize: bool,
    /// Whether the scan can use the connection of the transaction.
    use_main_connection: bool,
    /// Whether the row ids are read. They are of use to an UPDATE or DELETE only.
    emit_row_ids: bool,
    limit: String,
    filters: Vec<String>,
}

impl FunctionData for ScanData {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn modified_database(&self) -> Option<ByteString> {
        let modifies = self.options.modifies_database == Some(true);
        modifies
            .then(|| self.catalog.name().ok())
            .flatten()
            .map(Into::into)
    }
    fn reads_database(&self) -> bool {
        self.options.modifies_database.is_some()
    }
    fn call_return_type(&self) -> StatementReturnType {
        self.options.return_type
    }
}

impl ScanData {
    /// `pages` is negative for a table that has none of its own.
    pub fn new(
        catalog: Arc<PgCatalog>,
        client: Arc<FunctionClient>,
        source: Source,
        columns: Vec<ScanColumn>,
        mode: QueryMode,
        pages: i64,
        read_only: bool,
    ) -> Self {
        let text_fallback = catalog.tries_binary(mode, &client);
        let text = !text_fallback && catalog.uses_text(mode, &client);
        let by_page =
            settings::flag(&client, "pg_use_ctid_scan", true) && !text && catalog.version.major() >= 14;
        let pages_per_task = settings::value(&client, "pg_pages_per_task")
            .and_then(|pages| pages.as_u64())
            .filter(|pages| *pages > 0)
            .unwrap_or(DEFAULT_PAGES_PER_TASK);
        let pages = if by_page {
            u64::try_from(pages).unwrap_or(0)
        } else {
            0
        };
        let max_threads = if read_only && !text {
            usize::try_from(pages / pages_per_task)
                .unwrap_or(usize::MAX)
                .max(1)
        } else {
            1
        };
        Self {
            nan_as_null: settings::type_options(&client).numeric_nan_as_null,
            catalog,
            client,
            source,
            columns: columns.into(),
            options: QueryOptions::default(),
            text,
            text_fallback,
            plain: text_fallback || mode == QueryMode::PlainQueryBinary,
            pages,
            pages_per_task,
            max_threads,
            read_only,
            materialize: true,
            use_main_connection: true,
            emit_row_ids: false,
            limit: String::new(),
            filters: Vec::new(),
        }
    }

    pub fn of(data: Option<&dyn FunctionData>) -> Option<&Self> {
        data?.as_any().downcast_ref()
    }

    fn required(data: Option<&dyn FunctionData>) -> Result<&Self> {
        Self::of(data).ok_or_else(|| Error::internal("Missing Postgres scan data"))
    }

    /// Lets the server apply a LIMIT, which a single query then has to do.
    pub fn with_limit(&self, clause: &str) -> Self {
        Self {
            limit: clause.to_owned(),
            pages: 0,
            max_threads: 1,
            ..self.clone()
        }
    }

    /// Decides whether all rows are read first, and whether the transaction's connection reads.
    pub fn with_connection(&self, materialize: bool, use_main_connection: bool) -> Self {
        Self {
            materialize,
            use_main_connection,
            ..self.clone()
        }
    }

    fn rules(&self) -> Rules {
        Rules {
            redshift: self.catalog.version.redshift(),
            nan_as_null: self.nan_as_null,
        }
    }

    fn table_name(&self) -> &str {
        match &self.source {
            Source::Table { name, .. } => name,
            Source::Query { .. } => "",
        }
    }

    fn column(&self, id: u64) -> Option<&ScanColumn> {
        self.columns.get(usize::try_from(id).ok()?)
    }

    fn reads_text(&self, columns: &[u64]) -> bool {
        self.text
            || self.text_fallback
                && columns
                    .iter()
                    .filter_map(|id| self.column(*id))
                    .any(|column| column.postgres.annotation == Annotation::TextProtocolOnly)
    }

    /// Where the row id is among the columns, if it is read. The table of each row is then
    /// one more column at the end.
    fn row_id(&self, columns: &[u64]) -> Option<usize> {
        let is_read = self.emit_row_ids && matches!(self.source, Source::Table { .. });
        is_read
            .then(|| columns.iter().position(|id| *id == COLUMN_IDENTIFIER_ROW_ID))
            .flatten()
    }

    /// The types in which the scanned columns are read.
    fn read_columns(&self, columns: &[u64]) -> Result<Vec<ReadColumn>> {
        let table = (LogicalType::BIGINT, PostgresType::annotated(Annotation::Standard));
        columns
            .iter()
            .map(|id| {
                if *id == COLUMN_IDENTIFIER_ROW_ID {
                    return Ok((LogicalType::BIGINT, PostgresType::annotated(Annotation::Ctid)));
                }
                self.column(*id)
                    .map(|column| (column.logical_type.clone(), column.postgres.clone()))
                    .ok_or_else(|| Error::internal("Invalid Postgres projected column"))
            })
            .chain(self.row_id(columns).map(|_| Ok(table)))
            .collect()
    }

    /// The scanned columns as the server selects them, and whether that is another selection
    /// than the source has of itself (`WriteColumnNames`).
    fn selection(&self, columns: &[u64], text: bool) -> Result<(String, bool)> {
        let mut changed = self.columns.len() != columns.len();
        let mut selection = Vec::with_capacity(columns.len().max(1));
        for (position, id) in columns.iter().enumerate() {
            changed |= *id != position as u64;
            let Some(column) = self.column(*id) else {
                let row_id = if self.row_id(columns).is_some() {
                    "ctid"
                } else {
                    "NULL"
                };
                selection.push(row_id.to_owned());
                changed = true;
                continue;
            };
            let cast = self.cast(column, text)?;
            changed |= !cast.is_empty();
            selection.push(identifier(&column.name) + cast);
        }
        if self.row_id(columns).is_some() {
            selection.push("tableoid::BIGINT".into());
        }
        if selection.is_empty() {
            selection.push("NULL".into());
        }
        Ok((selection.join(", "), changed))
    }

    /// The cast of a type of which only the text is known here.
    fn cast(&self, column: &ScanColumn, text: bool) -> Result<&'static str> {
        let table = self.table_name();
        let postgres = &column.postgres;
        match postgres.annotation {
            Annotation::TextProtocolOnly if !text => {
                return Err(Error::not_implemented(format!(
                    "Error reading table \"{table}\" - column \"{}\" can only be read using the text protocol, use pg_query_mode = 'PLAIN_QUERY_TEXT'",
                    column.name
                )));
            }
            Annotation::CastToVarchar => return Ok("::VARCHAR"),
            _ => {}
        }
        if column.logical_type.id() == LogicalTypeId::List {
            let element = postgres.children.first();
            let cast = postgres.annotation == Annotation::Standard
                && element.is_some_and(|element| element.annotation == Annotation::CastToVarchar);
            return Ok(if cast { "::VARCHAR[]" } else { "" });
        }
        if contains_cast(postgres) {
            return Err(Error::not_implemented(format!(
                "Error reading table \"{table}\" - cast to varchar not implemented for composite column \"{}\" (type {})",
                column.name, column.logical_type
            )));
        }
        Ok("")
    }

    /// The query for the scanned columns, of the given pages if the scan is split.
    fn sql(&self, columns: &[u64], text: bool, pages: Option<(u64, u64)>) -> Result<String> {
        let (selection, changed) = self.selection(columns, text)?;
        let mut conditions = Vec::with_capacity(self.filters.len() + 1);
        conditions.extend(
            pages.map(|(first, last)| format!("ctid BETWEEN '({first},0)'::tid AND '({last},0)'::tid")),
        );
        conditions.extend(self.filters.iter().cloned());
        let filter = if conditions.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conditions.join(" AND "))
        };
        let query = match &self.source {
            Source::Table { relation, .. } => format!("SELECT {selection} FROM {relation} {filter}"),
            Source::Query { sql, .. } if !changed && filter.is_empty() && self.limit.is_empty() => {
                sql.clone()
            }
            Source::Query { sql, renamed, .. } => {
                let names = if *renamed {
                    let names: Vec<_> = self
                        .columns
                        .iter()
                        .map(|column| identifier(&column.name))
                        .collect();
                    format!("({})", names.join(", "))
                } else {
                    String::new()
                };
                format!("SELECT {selection} FROM ({sql}) AS __unnamed_subquery{names} {filter}")
            }
        };
        let query = query + &self.limit;
        Ok(if text || self.plain {
            query
        } else {
            format!("COPY ({query}) TO STDOUT (FORMAT \"binary\");")
        })
    }

    /// Starts to read the scanned columns.
    fn open(
        &self,
        connection: &Connection,
        columns: &[u64],
        pages: Option<(u64, u64)>,
    ) -> Result<Arc<Mutex<Cursor>>> {
        let text = self.reads_text(columns);
        let sql = self.sql(columns, text, pages)?;
        let read_as = ReadAs {
            columns: &self.read_columns(columns)?,
            text,
            nan_as_null: self.nan_as_null,
        };
        let prepared = self.options.prepared.as_deref();
        let cursor = if text || self.plain {
            let format = if text { Format::Text } else { Format::Binary };
            connection.read(&sql, &self.options.parameters, format, prepared, read_as)?
        } else {
            connection.read_copy(&sql, prepared, read_as)?
        };
        self.forget_catalog();
        Ok(cursor)
    }

    fn forget_catalog(&self) {
        if self.options.clear_cache && self.options.pinned.is_none() {
            self.catalog.clear_cache();
        }
    }
}

fn contains_cast(ty: &PostgresType) -> bool {
    ty.annotation == Annotation::CastToVarchar || ty.children.iter().any(contains_cast)
}

/// The connection that a scan shares with what comes before and after it.
#[derive(Debug)]
pub(super) enum Main {
    Transaction {
        transaction: Arc<PgTransaction>,
        /// Whether statements run in it, or before it begins.
        inside: bool,
    },
    /// A connection that the user has pinned, taken for the duration of the scan.
    Pinned(Box<Connection>, Arc<Pool>),
}

impl Main {
    pub fn of(catalog: &PgCatalog, client: &Arc<FunctionClient>, options: &QueryOptions) -> Result<Self> {
        let Some(id) = options.pinned else {
            return Ok(Self::Transaction {
                transaction: catalog.current(client)?,
                inside: !options.outside_transaction,
            });
        };
        let pool = catalog.pool.clone();
        let connection = Connection::new(pool.unpin(id)?, client.clone(), catalog.buffers().clone());
        Ok(Self::Pinned(Box::new(connection), pool))
    }

    pub fn connection(&self) -> Result<&Connection> {
        match self {
            Self::Transaction {
                transaction,
                inside: false,
            } => transaction.connection_without_transaction(),
            Self::Transaction { transaction, .. } => transaction.connection(),
            Self::Pinned(connection, _) => Ok(connection),
        }
    }
}

impl Drop for Main {
    fn drop(&mut self) {
        if let Self::Pinned(connection, pool) = self
            && let Some(lease) = connection.release()
        {
            // A connection that does not come back is missed when it is used again.
            let _ = pool.pin(lease);
        }
    }
}

#[derive(Debug, Default)]
struct Tasks {
    next_page: u64,
    next_batch: u64,
    /// Whether a thread has the first connection.
    started: bool,
}

#[derive(Debug)]
enum Output {
    /// The number of rows that a command has changed, until it is returned.
    Command(Mutex<Option<i64>>),
    Materialized(Arc<Mutex<Cursor>>),
    Tasks {
        tasks: Mutex<Tasks>,
        /// The snapshot of the transaction for the connections of other threads.
        snapshot: Option<String>,
    },
}

#[derive(Debug)]
struct Global {
    data: ScanData,
    columns: Vec<u64>,
    /// Where the row id is, and the tables that the rows are from.
    row_tables: Option<(usize, Arc<RowTables>)>,
    output: Output,
    // Dropped last: the cursors may read from it.
    main: Main,
}

/// The connection of a thread.
#[derive(Debug)]
enum Reading {
    Main,
    Own(Box<Connection>),
    /// There is no connection, or nothing to read any more.
    Finished,
}

#[derive(Debug)]
struct Local {
    reading: Reading,
    cursor: Option<Arc<Mutex<Cursor>>>,
    batch: u64,
}

impl Global {
    fn new(data: &ScanData, columns: &[u64]) -> Result<Self> {
        let mut data = data.clone();
        if let Source::Query { database, .. } = &data.source {
            data.catalog = super::attached(&data.client, database)?;
        }
        let is_table = matches!(data.source, Source::Table { .. });
        if is_table && !reads_only(&data.catalog, &data.client)? {
            // The transaction has written since the scan was bound.
            data.max_threads = 1;
            data.materialize = true;
            data.use_main_connection = true;
        }
        let main = Main::of(&data.catalog, &data.client, &data.options)?;
        let connection = main.connection()?;
        if let Some(prepared) = &data.options.prepared
            && (data.options.is_command || !data.use_main_connection)
        {
            connection.close(prepared)?;
        }
        for sql in &data.options.preliminary {
            connection.query(sql)?;
        }
        let output = if data.options.is_command {
            let Source::Query { sql, .. } = &data.source else {
                return Err(Error::internal("Postgres command without SQL"));
            };
            let changed = connection.command(sql, &data.options.parameters)?;
            data.forget_catalog();
            Output::Command(Mutex::new(Some(changed)))
        } else if data.materialize {
            let pages = (data.pages > 0).then_some((0, LAST_PAGE));
            let cursor = data.open(connection, columns, pages)?;
            lock(&cursor).materialize(data.catalog.buffers())?;
            Output::Materialized(cursor)
        } else {
            let snapshot = if data.max_threads > 1 && data.catalog.isolation() != "READ COMMITTED" {
                // A server that cannot export snapshots is read as it is.
                let exported = connection.query("SELECT pg_export_snapshot()").ok();
                exported.and_then(|result| result.get(0, 0).map(str::to_owned))
            } else {
                None
            };
            Output::Tasks {
                tasks: Mutex::default(),
                snapshot,
            }
        };
        let row_tables = match (&data.source, data.row_id(columns), &main) {
            (Source::Table { relation, .. }, Some(column), Main::Transaction { transaction, .. }) => {
                Some((column, transaction.row_tables(relation)))
            }
            _ => None,
        };
        Ok(Self {
            data,
            columns: columns.to_vec(),
            row_tables,
            output,
            main,
        })
    }

    fn local(&self) -> Result<Local> {
        let reading = match &self.output {
            Output::Tasks { tasks, snapshot } => self.reading(tasks, snapshot.as_deref())?,
            _ => Reading::Main,
        };
        let cursor = match &self.output {
            Output::Materialized(cursor) => Some(cursor.clone()),
            _ => None,
        };
        Ok(Local {
            reading,
            cursor,
            batch: 0,
        })
    }

    fn reading(&self, tasks: &Mutex<Tasks>, snapshot: Option<&str>) -> Result<Reading> {
        let first = !std::mem::replace(&mut lock_tasks(tasks).started, true);
        if first && self.data.use_main_connection {
            return Ok(Reading::Main);
        }
        let data = &self.data;
        let pool = &data.catalog.pool;
        let interrupted = data.client.interrupt_flag();
        let lease = with_oauth(&data.client, || {
            if first || pool.snapshot().0.max_connections == 0 {
                pool.force_acquire(interrupted.as_deref()).map(Some)
            } else {
                pool.try_acquire()
            }
        })?;
        // Without a connection this thread leaves the work to the others.
        let Some(lease) = lease else {
            return Ok(Reading::Finished);
        };
        let connection = Connection::new(lease, data.client.clone(), data.catalog.buffers().clone());
        connection.query(&begin(data.catalog.isolation(), data.catalog.is_read_only()))?;
        if let Some(snapshot) = snapshot {
            connection.query(&format!("SET TRANSACTION SNAPSHOT {}", literal(snapshot)))?;
        }
        for (option, setting) in [
            ("pg_statement_timeout_millis", "statement_timeout"),
            (
                "pg_idle_in_transaction_timeout_millis",
                "idle_in_transaction_session_timeout",
            ),
        ] {
            if let Some(timeout) = settings::value(&data.client, option).and_then(|value| value.as_u32()) {
                connection.query(&format!("SET {setting}={timeout}"))?;
            }
        }
        Ok(Reading::Own(Box::new(connection)))
    }

    /// The next pages to read, `None` in there if the scan is not split.
    fn next_task(&self, tasks: &Mutex<Tasks>) -> Option<(u64, Option<(u64, u64)>)> {
        let mut tasks = lock_tasks(tasks);
        let batch = tasks.next_batch;
        if self.data.pages == 0 {
            if batch > 0 {
                return None;
            }
            tasks.next_batch += 1;
            return Some((batch, None));
        }
        let first = tasks.next_page;
        if first >= self.data.pages {
            return None;
        }
        let mut last = first.saturating_add(self.data.pages_per_task);
        if last >= self.data.pages || last > LAST_PAGE {
            // The number of pages is an estimate.
            last = LAST_PAGE;
        }
        tasks.next_page = last;
        tasks.next_batch += 1;
        Some((batch, Some((first, last))))
    }

    fn next(&self, local: &mut Local) -> Result<Option<DataChunk>> {
        let Some(chunk) = self.next_rows(local)? else {
            return Ok(None);
        };
        Ok(Some(match &self.row_tables {
            Some((column, tables)) => tables.complete(chunk, *column)?,
            None => chunk,
        }))
    }

    fn next_rows(&self, local: &mut Local) -> Result<Option<DataChunk>> {
        let tasks = match &self.output {
            Output::Command(changed) => {
                let changed = changed.lock().unwrap_or_else(PoisonError::into_inner).take();
                return changed.map(|changed| self.command_row(changed)).transpose();
            }
            Output::Materialized(cursor) => return lock(cursor).next(),
            Output::Tasks { tasks, .. } => tasks,
        };
        loop {
            if let Some(cursor) = &local.cursor {
                if let Some(chunk) = lock(cursor).next()? {
                    return Ok(Some(chunk));
                }
                local.cursor = None;
            }
            let connection = match &local.reading {
                Reading::Main => self.main.connection()?,
                Reading::Own(connection) => connection,
                Reading::Finished => return Ok(None),
            };
            let Some((batch, pages)) = self.next_task(tasks) else {
                // Others can have the connection while the rows are worked on.
                local.reading = Reading::Finished;
                return Ok(None);
            };
            local.batch = batch;
            local.cursor = Some(self.data.open(connection, &self.columns, pages)?);
        }
    }

    /// The only row of a command. Its row id is of no use to anybody.
    fn command_row(&self, changed: i64) -> Result<DataChunk> {
        let mut chunk = DataChunk::with_types(&vec![LogicalType::BIGINT; self.columns.len()], 1);
        for (position, id) in self.columns.iter().enumerate() {
            let value = if *id == COLUMN_IDENTIFIER_ROW_ID {
                Value::null(LogicalType::BIGINT)
            } else {
                Value::bigint(changed)
            };
            chunk.column_mut(position).set_value(0, &value)?;
        }
        chunk.set_len(1);
        Ok(chunk)
    }
}

fn lock_tasks(tasks: &Mutex<Tasks>) -> std::sync::MutexGuard<'_, Tasks> {
    tasks.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether the client's transaction has not written to the database.
fn reads_only(catalog: &PgCatalog, client: &FunctionClient) -> Result<bool> {
    let transaction = client
        .active_transaction()
        .ok_or_else(|| Error::internal("Postgres scan without transaction"))?;
    let transaction = transaction
        .downcast_ref::<Transaction>()
        .ok_or_else(|| Error::internal("Invalid Postgres transaction state"))?;
    let name = catalog.name()?;
    let modified = transaction.modified_database();
    Ok(!modified.is_some_and(|modified| modified.eq_ignore_ascii_case(name.as_bytes())))
}

fn global(state: &ParallelScanGlobal) -> Result<&Global> {
    state
        .as_ref()
        .downcast_ref::<Global>()
        .ok_or_else(|| Error::internal("Invalid Postgres scan state"))
}

/// A function that scans [`ScanData`].
pub(super) fn function(name: &str, arguments: Vec<LogicalType>) -> TableFunction {
    let mut function = TableFunction::new(name, arguments);
    function.projection_pushdown = true;
    function.projected_output = true;
    function.prepare_modify = Some(Arc::new(|data| {
        let data = ScanData::required(Some(data))?;
        Ok(Arc::new(ScanData {
            materialize: true,
            max_threads: 1,
            use_main_connection: true,
            emit_row_ids: true,
            ..data.clone()
        }))
    }));
    function.parallel_scan = Some(ParallelTableScan {
        init_global: Arc::new(|data, columns, _, _| {
            Ok(Arc::new(Global::new(ScanData::required(data)?, columns)?) as ParallelScanGlobal)
        }),
        init_local: Arc::new(|state| Ok(Box::new(global(state)?.local()?) as ParallelScanLocal)),
        scan: Arc::new(|_, _, state, local, output| {
            let local = local
                .downcast_mut::<Local>()
                .ok_or_else(|| Error::internal("Invalid local Postgres scan"))?;
            let chunk = global(state)?.next(local)?;
            let has_rows = chunk.is_some();
            match chunk {
                Some(chunk) => *output = chunk,
                None => output.set_len(0),
            }
            Ok(has_rows)
        }),
        max_threads: Arc::new(|state| {
            global(state).map_or(1, |state| match &state.output {
                Output::Tasks { .. } => state.data.max_threads,
                _ => 1,
            })
        }),
        batch_index: Arc::new(|_, local| local.downcast_ref::<Local>().map_or(0, |local| local.batch)),
        partition_data: None,
        metrics: None,
        dynamic_to_string: None,
    });
    function
}

/// About how many rows a table has. Its pages have a header of 23 bytes and rows with
/// another one; a column takes 8 bytes on average.
fn estimated_rows(data: &ScanData) -> u64 {
    let row_size = 23 + 8 * data.columns.len() as u64;
    let rows_per_page = ((8192 - 23) / row_size).max(1);
    data.pages.saturating_mul(rows_per_page)
}

fn push_filters(data: &ScanData, columns: &[u64], filters: &TableFilterSet) -> Result<ScanData> {
    let mut conditions = Vec::with_capacity(filters.filters.len());
    for (position, filter) in &filters.filters {
        let id = *columns
            .get(*position)
            .ok_or_else(|| Error::internal("Invalid Postgres filter column"))?;
        let condition = filter::condition(data.column(id), filter, data.rules());
        if condition.is_none() && filter::is_optional(filter) {
            continue;
        }
        let condition = condition.ok_or_else(|| {
            let name = data.column(id).map_or("rowid", |column| &column.name);
            Error::not_implemented(byte_format!(
                "Unsupported filter pushdown, use 'pg_enable_filter_pushdown=FALSE' to disable pushdowns. Problematic filter: \"{}\"",
                filter.to_explain_string(name)
            ))
        })?;
        conditions.push(condition);
    }
    Ok(ScanData {
        filters: conditions,
        ..data.clone()
    })
}

/// The scan of a table of the server.
pub(super) fn table(
    catalog: &Arc<PgCatalog>,
    client: &Arc<FunctionClient>,
    table: &PgTable,
) -> Result<BackendScan> {
    let columns = table
        .columns
        .iter()
        .map(|column| ScanColumn {
            name: column.name.clone(),
            logical_type: column.logical_type.clone(),
            postgres: column.postgres.clone(),
            is_text: column.is_text(),
        })
        .collect();
    let source = Source::Table {
        relation: table.relation(),
        name: table.name.clone(),
    };
    let data = ScanData::new(
        catalog.clone(),
        client.clone(),
        source,
        columns,
        QueryMode::of(client)?,
        table.page_count(),
        reads_only(catalog, client)?,
    );
    let mut function = function("postgres_scan", Vec::new());
    function.cardinality = Some(Arc::new(|data| ScanData::of(data).map(estimated_rows)));
    function.static_explain = Some(Arc::new(|data| {
        let table = ScanData::of(data).map(ScanData::table_name);
        table
            .map(|table| ("Table".into(), table.into()))
            .into_iter()
            .collect()
    }));
    function.filter_pushdown = settings::flag(client, "pg_enable_filter_pushdown", true);
    function.filter_support = Some(Arc::new(|data, column, filter| {
        let (Some(data), Some(filter)) = (ScanData::of(Some(data)), filter.downcast_ref::<TableFilter>())
        else {
            return false;
        };
        filter::condition(data.columns.get(column), filter, data.rules()).is_some()
    }));
    function.pushdown_filters = Some(Arc::new(|data, columns, filters| {
        let filters = filters
            .downcast_ref::<TableFilterSet>()
            .ok_or_else(|| Error::internal("Invalid Postgres table filters"))?;
        Ok(Arc::new(push_filters(
            ScanData::required(Some(data))?,
            columns,
            filters,
        )?))
    }));
    Ok(BackendScan {
        function,
        bind_data: Some(Arc::new(data)),
        virtual_columns: vec![(COLUMN_IDENTIFIER_ROW_ID, "rowid".into(), LogicalType::BIGINT)],
    })
}
