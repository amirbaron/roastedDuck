//! INSERT and CREATE TABLE AS into an attached server (`QuackInsert`): the rows go there in
//! batches, into a statement that already runs.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use roastedduck_ast::keyword::sql_string_bytes;
use roastedduck_common::tree_renderer::RenderParams;
use roastedduck_common::{ByteString, Error, Result, byte_format};
use roastedduck_execution::operators::{RemoteInsertInput, SinkOrder};
use roastedduck_execution::{ErasedSource, ExecutionContext, PhysicalRef, SinkState, Source, SourceResult};
use roastedduck_quack::message::PrepareRequest;
use roastedduck_types::{DataChunk, LogicalType, Uuid, Value, Vector};

use super::catalog::QuackCatalog;
use super::client::Caller;
use super::rebalancer::{BatchSink, Rebalancer, StreamOperator};
use super::scan::random_uuid;
use super::send::Sender;

/// The table the rows go to.
#[derive(Debug)]
pub(super) struct Target {
    pub name: ByteString,
    /// Its name at the server.
    pub remote_name: ByteString,
    /// The statement that creates it first, for CREATE TABLE AS.
    pub create: Option<ByteString>,
}

/// The insertion of the rows of a plan into a table of `catalog`.
pub(super) fn plan(catalog: Arc<QuackCatalog>, target: Target, input: RemoteInsertInput) -> PhysicalRef {
    Arc::new(BatchSink {
        stream: InsertStatement {
            catalog,
            target,
            types: input.rows.types().to_vec(),
            is_ordered: input.order != SinkOrder::Unordered,
            client: input.client,
            transaction: input.transaction,
        },
        order: input.order,
        types: vec![LogicalType::BIGINT],
        children: [input.rows],
    })
}

#[derive(Debug)]
struct InsertStatement {
    catalog: Arc<QuackCatalog>,
    target: Target,
    types: Vec<LogicalType>,
    is_ordered: bool,
    client: Arc<roastedduck_function::FunctionClient>,
    transaction: Arc<roastedduck_catalog::Transaction>,
}

/// A NULL of the type of the rows, so that the server can plan the statement before any come.
fn prototype(types: &[LogicalType]) -> ByteString {
    let columns: Vec<ByteString> = types
        .iter()
        .enumerate()
        .map(|(index, ty)| byte_format!("col{index} {ty}"))
        .collect();
    byte_format!("NULL::STRUCT({})", ByteString::join(&columns, ", "))
}

impl StreamOperator for InsertStatement {
    type Emitter = Sender;

    fn name(&self) -> &'static str {
        if self.target.create.is_some() {
            "QUACK_CREATE_TABLE_AS"
        } else {
            "QUACK_INSERT"
        }
    }

    fn params(&self) -> RenderParams {
        let mut params = RenderParams::new();
        params.insert("Table Name", self.target.name.clone());
        params
    }

    fn as_source(operator: &BatchSink<Self>) -> Option<&dyn ErasedSource> {
        Some(operator)
    }

    fn open(&self) -> Result<Sender> {
        let connection = self.catalog.connection();
        connection.check_usable(&self.client)?;
        let transaction = self.catalog.write(&self.client, &self.transaction)?;
        if let Some(create) = &self.target.create {
            transaction.change_catalog(create.clone())?;
        }
        if self.client.is_transaction_explicit() {
            transaction.begin()?;
        }
        let stream_id = Value::uuid(Uuid(random_uuid()?)).to_varchar()?;
        let query_uuid = random_uuid()?;
        let sql = byte_format!(
            "INSERT INTO {} SELECT * FROM scan_data_from_quack_client({}, {}, ordered := {})",
            self.target.remote_name,
            sql_string_bytes(stream_id.as_bytes()),
            prototype(&self.types),
            self.is_ordered
        );
        // The first batch only finds the statement once it is planned, so this waits for that.
        // There are no rows to answer with before the last batch.
        let caller = Caller::of(&self.client);
        connection.prepare(
            &caller,
            PrepareRequest {
                sql,
                query_uuid,
                inline_rows: Some(0),
            },
        )?;
        Ok(Sender::new(Arc::clone(connection), caller, stream_id, query_uuid))
    }
}

/// Returns the number of rows.
impl Source for BatchSink<InsertStatement> {
    type Global = (SinkState, AtomicBool);
    type Local = ();

    fn global_source_state(&self, _: &ExecutionContext, sink: Option<&SinkState>) -> Result<Self::Global> {
        let sink = sink.ok_or_else(|| Error::internal("a Quack INSERT without its sink"))?;
        Ok((sink.clone(), AtomicBool::new(false)))
    }

    fn local_source_state(&self, _: &ExecutionContext, _: &Self::Global) -> Result<()> {
        Ok(())
    }

    fn get_data(
        &self,
        _: &ExecutionContext,
        chunk: &mut DataChunk,
        (sink, is_done): &Self::Global,
        (): &mut (),
    ) -> Result<SourceResult> {
        if is_done.swap(true, Ordering::AcqRel) {
            chunk.set_len(0);
            return Ok(SourceResult::Finished);
        }
        let sink = sink
            .downcast_ref::<Rebalancer<Sender>>()
            .ok_or_else(|| Error::internal("a Quack INSERT with the sink of another operator"))?;
        let rows = sink.emitter().inserted().unwrap_or_else(|| sink.rows());
        let rows = Value::bigint(i64::try_from(rows).unwrap_or(i64::MAX));
        *chunk = DataChunk::new(vec![Vector::constant(&rows)?], 1);
        Ok(SourceResult::Finished)
    }
}
