//! The positional join (DuckDB's `PhysicalPositionalJoin`): row `i` of the left input is
//! joined with row `i` of the right input; the shorter side is padded with NULLs.

use std::sync::{Arc, Mutex, PoisonError};

use roastedduck_common::{Error, Result};
use roastedduck_types::vector_ops::copy_rows;
use roastedduck_types::{DataChunk, LogicalType, Vector};

use super::super::kept_rows::{KeptRows, KeptRowsScan, RowKeeper};
use super::null_columns;
use crate::operator::{ErasedOperator, ErasedSink, ErasedSource, PhysicalOperator, PhysicalRef, SinkState};
use crate::{
    ExecutionContext, Operator, OperatorResult, Sink, SinkFinalize, SinkResult, Source, SourceResult,
};

/// A join by row position; see the module docs.
#[derive(Debug)]
pub struct PhysicalPositionalJoin {
    types: Vec<LogicalType>,
    left_types: Vec<LogicalType>,
    right_types: Vec<LogicalType>,
    children: [PhysicalRef; 2],
}

impl PhysicalPositionalJoin {
    /// A positional join of `left` and `right`.
    pub fn new(types: Vec<LogicalType>, left: PhysicalRef, right: PhysicalRef) -> Self {
        Self {
            types,
            left_types: left.types().to_vec(),
            right_types: right.types().to_vec(),
            children: [left, right],
        }
    }
}

impl PhysicalOperator for PhysicalPositionalJoin {
    fn name(&self) -> &'static str {
        "POSITIONAL_JOIN"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[PhysicalRef] {
        &self.children
    }
    fn as_sink(&self) -> Option<&dyn ErasedSink> {
        Some(self)
    }
    fn as_operator(&self) -> Option<&dyn ErasedOperator> {
        Some(self)
    }
    fn as_source(&self) -> Option<&dyn ErasedSource> {
        // Positional joins are always outer: the rest of the right side follows.
        Some(self)
    }
}

/// The materialized right side and the position of the next right row
/// (DuckDB's `PositionalJoinGlobalState`).
#[derive(Debug)]
pub struct PositionalJoinGlobalState {
    added: Mutex<RowKeeper>,
    right: Mutex<RightRows>,
}

/// The right rows, read once from the first to the last.
#[derive(Debug, Default)]
struct RightRows {
    rows: KeptRows,
    scan: KeptRowsScan,
    /// The chunk being read, and how many of its rows were.
    chunk: DataChunk,
    position: usize,
    next_chunk: usize,
}

impl RightRows {
    /// The number of unread rows of the current chunk, after reading the next one if there are
    /// none; 0 at the end (`InitializeScan`, `Refill`).
    fn refill(&mut self) -> Result<usize> {
        if self.position == self.chunk.len() && self.next_chunk < self.rows.chunk_count() {
            self.rows.read(&mut self.scan, self.next_chunk, &mut self.chunk)?;
            self.next_chunk += 1;
            self.position = 0;
        }
        Ok(self.chunk.len() - self.position)
    }

    /// The next `count` rows of columns of `types`, NULL past the end (`CopyData`).
    fn next(&mut self, types: &[LogicalType], count: usize) -> Result<Vec<Vector>> {
        let available = self.refill()?;
        if available == 0 {
            return Ok(null_columns(types));
        }
        if self.position == 0 && available == count {
            self.position = count;
            return Ok(self.chunk.columns().to_vec());
        }
        let mut columns: Vec<Vector> = types.iter().map(|ty| Vector::flat(ty.clone(), count)).collect();
        let mut filled = 0;
        while filled < count {
            let rows = self.refill()?.min(count - filled);
            if rows == 0 {
                break;
            }
            for (source, target) in self.chunk.columns().iter().zip(&mut columns) {
                copy_rows(source, self.position, rows, target, filled)?;
            }
            self.position += rows;
            filled += rows;
        }
        for column in &mut columns {
            for row in filled..count {
                column.set_null(row);
            }
        }
        Ok(columns)
    }
}

impl Sink for PhysicalPositionalJoin {
    type Global = PositionalJoinGlobalState;
    type Local = ();

    fn global_sink_state(&self, ctx: &ExecutionContext) -> Result<PositionalJoinGlobalState> {
        Ok(PositionalJoinGlobalState {
            added: Mutex::new(RowKeeper::new(&ctx.env.buffer_manager)),
            right: Mutex::default(),
        })
    }

    fn local_sink_state(&self, _: &ExecutionContext, _: &PositionalJoinGlobalState) -> Result<()> {
        Ok(())
    }

    fn sink(
        &self,
        _: &ExecutionContext,
        chunk: &DataChunk,
        global: &PositionalJoinGlobalState,
        (): &mut (),
    ) -> Result<SinkResult> {
        let mut added = global.added.lock().unwrap_or_else(PoisonError::into_inner);
        added.push(chunk)?;
        Ok(SinkResult::NeedMoreInput)
    }

    fn combine(&self, _: &ExecutionContext, _: &PositionalJoinGlobalState, (): ()) -> Result<()> {
        Ok(())
    }

    fn finalize(&self, _: &ExecutionContext, global: &mut PositionalJoinGlobalState) -> Result<SinkFinalize> {
        let added = global.added.get_mut().unwrap_or_else(PoisonError::into_inner);
        let right = global.right.get_mut().unwrap_or_else(PoisonError::into_inner);
        right.rows = added.take();
        Ok(SinkFinalize::Ready)
    }
}

impl Operator for PhysicalPositionalJoin {
    type Global = SinkState;
    type Local = ();

    fn global_operator_state(&self, _: &ExecutionContext) -> Result<SinkState> {
        Err(Error::internal("positional join requires its sink state"))
    }

    fn global_operator_state_with_sink(
        &self,
        _: &ExecutionContext,
        sink: Option<&SinkState>,
    ) -> Result<SinkState> {
        sink.map(Arc::clone)
            .ok_or_else(|| Error::internal("positional join requires its sink state"))
    }

    fn local_operator_state(&self, _: &ExecutionContext, _: &SinkState) -> Result<()> {
        Ok(())
    }

    /// The input with the next right rows (`PositionalJoinGlobalState::Execute`).
    fn execute(
        &self,
        _: &ExecutionContext,
        input: &DataChunk,
        output: &mut DataChunk,
        sink: &SinkState,
        (): &mut (),
    ) -> Result<OperatorResult> {
        let global = super::sink_state::<PositionalJoinGlobalState>(sink, "positional join")?;
        let mut right = global.right.lock().unwrap_or_else(PoisonError::into_inner);
        let count = input.len();
        let mut columns = input.columns().to_vec();
        columns.extend(right.next(&self.right_types, count)?);
        output.set_columns(columns, count);
        Ok(OperatorResult::NeedMoreInput)
    }
}

impl Source for PhysicalPositionalJoin {
    type Global = SinkState;
    type Local = ();

    fn global_source_state(&self, _: &ExecutionContext, sink: Option<&SinkState>) -> Result<SinkState> {
        sink.map(Arc::clone)
            .ok_or_else(|| Error::internal("positional join source requires its sink state"))
    }

    fn local_source_state(&self, _: &ExecutionContext, _: &SinkState) -> Result<()> {
        Ok(())
    }

    /// The right rows past the end of the left input, with NULL left columns
    /// (`PositionalJoinGlobalState::GetData`).
    fn get_data(
        &self,
        _: &ExecutionContext,
        chunk: &mut DataChunk,
        sink: &SinkState,
        (): &mut (),
    ) -> Result<SourceResult> {
        let global = super::sink_state::<PositionalJoinGlobalState>(sink, "positional join")?;
        let mut right = global.right.lock().unwrap_or_else(PoisonError::into_inner);
        let count = right.refill()?;
        if count == 0 {
            return Ok(SourceResult::Finished);
        }
        let mut columns = null_columns(&self.left_types);
        columns.extend(right.next(&self.right_types, count)?);
        chunk.set_columns(columns, count);
        Ok(SourceResult::HaveMoreOutput)
    }
}
