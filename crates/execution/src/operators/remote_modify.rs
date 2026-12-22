//! Changes of a table that a server owns (`postgres_insert.cpp`, `postgres_update.cpp`,
//! `postgres_delete.cpp` of `DuckDB`'s postgres extension). The rows go to the server while
//! they arrive, unless a scan of the statement would then see them.
use crate::operator::{ErasedSink, ErasedSource, PhysicalOperator, PhysicalRef, SinkState};
use crate::{ExecutionContext, Sink, SinkFinalize, SinkResult, Source, SourceResult};
use roastedduck_ast::{CreateInfo, CreateInfoKind, OnCreateConflict};
use roastedduck_catalog::backend::{TableBackend, TableMutation};
use roastedduck_catalog::{Catalog, CatalogEntry, CatalogType, EntryKind, Transaction};
use roastedduck_common::tree_renderer::RenderParams;
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::FunctionClient;
use roastedduck_row::{ColumnDataAppendState, ColumnDataCollection};
use roastedduck_types::{DataChunk, LogicalType, Value, Vector};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

#[derive(Debug)]
pub enum RemoteModifyTarget {
    Insert,
    /// The updated columns, and whether one of them gets its default.
    Update(Vec<usize>, bool),
    /// The column of the input with the row id.
    Delete(usize),
}

#[derive(Debug)]
enum Statement {
    Modify {
        table: Arc<dyn TableBackend>,
        name: ByteString,
        target: RemoteModifyTarget,
    },
    CreateTableAs {
        catalog: Arc<Catalog>,
        info: Box<CreateInfo>,
    },
}

#[derive(Debug)]
pub struct PhysicalRemoteModify {
    child: [PhysicalRef; 1],
    statement: Statement,
    transaction: Arc<Transaction>,
    client: Arc<FunctionClient>,
    types: Vec<LogicalType>,
    buffered: bool,
}

impl PhysicalRemoteModify {
    /// Fails if `entry` is not a table of a server.
    pub fn new(
        child: PhysicalRef,
        entry: &CatalogEntry,
        target: RemoteModifyTarget,
        transaction: Arc<Transaction>,
        client: Arc<FunctionClient>,
    ) -> Result<Self> {
        let statement = Statement::Modify {
            table: backend(entry)?,
            name: entry.name().clone(),
            target,
        };
        Ok(Self::of(child, statement, transaction, client))
    }

    pub fn create_table_as(
        child: PhysicalRef,
        catalog: Arc<Catalog>,
        info: CreateInfo,
        transaction: Arc<Transaction>,
        client: Arc<FunctionClient>,
    ) -> Self {
        let info = Box::new(info);
        Self::of(
            child,
            Statement::CreateTableAs { catalog, info },
            transaction,
            client,
        )
    }

    fn of(
        child: PhysicalRef,
        statement: Statement,
        transaction: Arc<Transaction>,
        client: Arc<FunctionClient>,
    ) -> Self {
        Self {
            child: [child],
            statement,
            transaction,
            client,
            types: vec![LogicalType::BIGINT],
            buffered: false,
        }
    }

    /// Reads all input before the server changes anything.
    #[must_use]
    pub fn with_buffered_input(mut self, buffered: bool) -> Self {
        self.buffered = buffered;
        self
    }

    /// `None` if there is nothing to do, as the table exists.
    fn begin(&self) -> Result<Option<Box<dyn TableMutation>>> {
        let (client, transaction) = (&self.client, &*self.transaction);
        match &self.statement {
            Statement::Modify { table, target, .. } => match target {
                RemoteModifyTarget::Insert => table.begin_insert(client, transaction),
                RemoteModifyTarget::Update(columns, defaults) => {
                    table.begin_update(client, transaction, columns, *defaults)
                }
                RemoteModifyTarget::Delete(row_id) => table.begin_delete(client, transaction, *row_id),
            },
            Statement::CreateTableAs { catalog, info } => {
                let backend_catalog = catalog
                    .backend()
                    .ok_or_else(|| Error::internal("CREATE TABLE AS for a catalog without a server"))?;
                if info.on_conflict == OnCreateConflict::IgnoreOnConflict {
                    let table = created_name(info)?;
                    let existing =
                        catalog.lookup_entry(client, transaction, CatalogType::Table, &info.schema, table)?;
                    if existing.is_some() {
                        return Ok(None);
                    }
                }
                let entry = backend_catalog
                    .create(client, transaction, info)?
                    .ok_or_else(|| Error::internal("CREATE TABLE AS without a table"))?;
                backend(&entry)?.begin_insert(client, transaction)
            }
        }
        .map(Some)
    }
}

fn backend(entry: &CatalogEntry) -> Result<Arc<dyn TableBackend>> {
    match &entry.kind {
        EntryKind::Table(table) => table.backend.clone(),
        _ => None,
    }
    .ok_or_else(|| Error::internal("the change of a table that has no server"))
}

fn created_name(info: &CreateInfo) -> Result<&ByteString> {
    match &info.kind {
        CreateInfoKind::Table(table) => Ok(&table.table),
        _ => Err(Error::internal("CREATE TABLE AS without a table definition")),
    }
}

impl PhysicalOperator for PhysicalRemoteModify {
    fn sink_order_dependent(&self) -> bool {
        true
    }
    fn name(&self) -> &'static str {
        match &self.statement {
            Statement::CreateTableAs { .. } => "PG_CREATE_TABLE_AS",
            Statement::Modify { target, .. } => match target {
                RemoteModifyTarget::Insert => "PG_INSERT",
                RemoteModifyTarget::Update(..) => "PG_UPDATE",
                RemoteModifyTarget::Delete(_) => "PG_DELETE",
            },
        }
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[PhysicalRef] {
        &self.child
    }
    fn as_sink(&self) -> Option<&dyn ErasedSink> {
        Some(self)
    }
    fn as_source(&self) -> Option<&dyn ErasedSource> {
        Some(self)
    }
    fn params_to_string(&self, _estimated_cardinality: u64) -> RenderParams {
        let mut params = RenderParams::default();
        let name = match &self.statement {
            Statement::Modify { name, .. } => Some(name),
            Statement::CreateTableAs { info, .. } => created_name(info).ok(),
        };
        if let Some(name) = name {
            params.insert("Table Name", name.clone());
        }
        params
    }
}

#[derive(Debug)]
pub struct Global {
    /// The rows of a statement that reads all of them first.
    input: Option<Mutex<(ColumnDataCollection, ColumnDataAppendState)>>,
    /// `None` if there is nothing to do.
    mutation: Option<Mutex<Box<dyn TableMutation>>>,
    count: AtomicU64,
}

fn lock<T: ?Sized>(state: &Mutex<T>) -> MutexGuard<'_, T> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Sink for PhysicalRemoteModify {
    type Global = Global;
    type Local = ();

    fn global_sink_state(&self, context: &ExecutionContext) -> Result<Global> {
        let input = if self.buffered {
            let rows = ColumnDataCollection::new(
                context.env.buffer_manager.clone(),
                self.child[0].types().to_vec(),
                roastedduck_buffer::MemoryTag::ColumnData,
            )?;
            Some(Mutex::new((rows, ColumnDataAppendState::default())))
        } else {
            None
        };
        let mutation = if self.buffered { None } else { self.begin()? };
        Ok(Global {
            input,
            mutation: mutation.map(Mutex::new),
            count: AtomicU64::new(0),
        })
    }

    fn local_sink_state(&self, _: &ExecutionContext, _: &Global) -> Result<()> {
        Ok(())
    }

    fn sink(
        &self,
        _: &ExecutionContext,
        chunk: &DataChunk,
        global: &Global,
        (): &mut (),
    ) -> Result<SinkResult> {
        if let Some(input) = &global.input {
            let (rows, state) = &mut *lock(input);
            rows.append(state, chunk)?;
        } else if let Some(mutation) = &global.mutation {
            lock(mutation).sink(chunk)?;
        } else {
            return Ok(SinkResult::Finished);
        }
        Ok(SinkResult::NeedMoreInput)
    }

    fn combine(&self, _: &ExecutionContext, _: &Global, (): ()) -> Result<()> {
        Ok(())
    }

    fn finalize(&self, _: &ExecutionContext, global: &mut Global) -> Result<SinkFinalize> {
        let count = if let Some(input) = &global.input {
            let Some(mut mutation) = self.begin()? else {
                return Ok(SinkFinalize::Ready);
            };
            let (rows, _) = &*lock(input);
            let mut state = rows.initialize_scan();
            while let Some(chunk) = rows.scan(&mut state)? {
                mutation.sink(&chunk)?;
            }
            mutation.finish()?
        } else if let Some(mutation) = &global.mutation {
            lock(mutation).finish()?
        } else {
            0
        };
        global.count.store(count, Ordering::Release);
        Ok(SinkFinalize::Ready)
    }
}

impl Source for PhysicalRemoteModify {
    type Global = (SinkState, AtomicBool);
    type Local = ();

    fn global_source_state(&self, _: &ExecutionContext, sink: Option<&SinkState>) -> Result<Self::Global> {
        let sink = sink.ok_or_else(|| Error::internal("a remote change without a sink state"))?;
        Ok((sink.clone(), AtomicBool::new(false)))
    }

    fn local_source_state(&self, _: &ExecutionContext, _: &Self::Global) -> Result<()> {
        Ok(())
    }

    fn get_data(
        &self,
        _: &ExecutionContext,
        chunk: &mut DataChunk,
        (sink, done): &Self::Global,
        (): &mut (),
    ) -> Result<SourceResult> {
        if done.swap(true, Ordering::AcqRel) {
            chunk.set_len(0);
            return Ok(SourceResult::Finished);
        }
        let global = sink
            .downcast_ref::<Global>()
            .ok_or_else(|| Error::internal("a remote change with another sink state"))?;
        let count = Value::bigint(global.count.load(Ordering::Acquire).cast_signed());
        *chunk = DataChunk::new(vec![Vector::constant(&count)?], 1);
        Ok(SourceResult::Finished)
    }
}
