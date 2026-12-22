//! `EXPLAIN ANALYZE` (DuckDB's `PhysicalExplainAnalyze`): runs the plan, discarding its
//! rows, then returns the query's profile.

use std::sync::{Mutex, PoisonError};

use roastedduck_ast::ExplainFormat;
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_types::{DataChunk, LogicalType, Value};

use crate::operator::{ErasedSink, ErasedSource, PhysicalOperator, PhysicalRef, SinkState};
use crate::{ExecutionContext, Sink, SinkFinalize, SinkResult, Source, SourceResult};

/// The root of an `EXPLAIN ANALYZE` plan (DuckDB's `PhysicalExplainAnalyze`).
#[derive(Debug)]
pub struct PhysicalExplainAnalyze {
    types: Vec<LogicalType>,
    format: ExplainFormat,
    children: [PhysicalRef; 1],
}

impl PhysicalExplainAnalyze {
    pub(crate) fn new(types: Vec<LogicalType>, format: ExplainFormat, child: PhysicalRef) -> Self {
        Self {
            types,
            format,
            children: [child],
        }
    }
}

impl PhysicalOperator for PhysicalExplainAnalyze {
    fn name(&self) -> &'static str {
        "EXPLAIN_ANALYZE"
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
    fn as_source(&self) -> Option<&dyn ErasedSource> {
        Some(self)
    }
}

impl Sink for PhysicalExplainAnalyze {
    /// The rendered profile, once the plan ran.
    type Global = ByteString;
    type Local = ();

    fn global_sink_state(&self, _: &ExecutionContext) -> Result<ByteString> {
        Ok(ByteString::new())
    }

    fn local_sink_state(&self, _: &ExecutionContext, _: &ByteString) -> Result<()> {
        Ok(())
    }

    fn sink(&self, _: &ExecutionContext, _: &DataChunk, _: &ByteString, (): &mut ()) -> Result<SinkResult> {
        Ok(SinkResult::NeedMoreInput)
    }

    fn combine(&self, _: &ExecutionContext, _: &ByteString, (): ()) -> Result<()> {
        Ok(())
    }

    fn finalize(&self, ctx: &ExecutionContext, analyzed_plan: &mut ByteString) -> Result<SinkFinalize> {
        let profiler = ctx
            .profiler
            .as_ref()
            .ok_or_else(|| Error::internal("EXPLAIN ANALYZE of a query without a profiler"))?;
        let state_info = roastedduck_function::file_system::opener()
            .map(|client| client.http_stats().render())
            .unwrap_or_default();
        profiler.finalize(state_info);
        *analyzed_plan = profiler.to_string(self.format, profiler.options())?;
        Ok(SinkFinalize::Ready)
    }
}

/// The row to return, until it was.
#[derive(Debug)]
pub struct AnalyzedPlan(Mutex<Option<ByteString>>);

impl Source for PhysicalExplainAnalyze {
    type Global = AnalyzedPlan;
    type Local = ();

    fn global_source_state(&self, _: &ExecutionContext, sink: Option<&SinkState>) -> Result<AnalyzedPlan> {
        let plan = sink
            .and_then(|sink| sink.downcast_ref::<ByteString>())
            .ok_or_else(|| Error::internal("EXPLAIN ANALYZE read before its plan ran"))?;
        Ok(AnalyzedPlan(Mutex::new(Some(plan.clone()))))
    }

    fn local_source_state(&self, _: &ExecutionContext, _: &AnalyzedPlan) -> Result<()> {
        Ok(())
    }

    fn get_data(
        &self,
        _: &ExecutionContext,
        chunk: &mut DataChunk,
        plan: &AnalyzedPlan,
        (): &mut (),
    ) -> Result<SourceResult> {
        if let Some(plan) = plan.0.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let mut output = DataChunk::with_types(&self.types, 1);
            output
                .column_mut(0)
                .set_value(0, &Value::varchar("analyzed_plan"))?;
            output.column_mut(1).set_value(0, &Value::try_varchar(&plan)?)?;
            output.set_len(1);
            *chunk = output;
        }
        Ok(SourceResult::Finished)
    }
}
