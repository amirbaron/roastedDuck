use std::sync::{Mutex, PoisonError};
use std::sync::atomic::{AtomicUsize, Ordering};

use roastedduck_ast::{SampleMethod, SampleOptions};
use roastedduck_common::tree_renderer::RenderParams;
use roastedduck_common::{Error, Result};
use roastedduck_function::random::RandomEngine;
use roastedduck_storage::table::SystemRowSample;
use roastedduck_types::{DataChunk, LogicalType, SelectionVector};

use crate::operator::{ErasedOperator, ErasedSink, ErasedSource, PhysicalOperator, PhysicalRef, SinkState, set_estimated_cardinality};
use crate::sample::{ReservoirSample, ReservoirSamplePercentage};
use crate::{
    ExecutionContext, Operator, OperatorResult, Sink, SinkFinalize, SinkResult, Source, SourceResult,
};

/// The seed of a sample, which the physical planner always sets.
fn seed(options: &SampleOptions) -> Result<u64> {
    options
        .seed
        .ok_or_else(|| Error::internal("sample without a seed"))
}

/// `USING SAMPLE ... (reservoir)` (DuckDB's `PhysicalReservoirSample`): every input row
/// goes through one reservoir sample, which is emitted at the end.
#[derive(Debug)]
pub struct PhysicalReservoirSample {
    types: Vec<LogicalType>,
    options: SampleOptions,
    children: [PhysicalRef; 1],
}

impl PhysicalReservoirSample {
    pub fn new(types: Vec<LogicalType>, options: SampleOptions, child: PhysicalRef) -> Self {
        Self {
            types,
            options,
            children: [child],
        }
    }

    /// A fresh sample, or `None` for a sample of zero rows (`SampleGlobalSinkState`).
    fn new_sample(&self, ctx: &ExecutionContext) -> Result<Option<BlockingSample>> {
        let seed = seed(&self.options)?;
        if self.options.is_percentage {
            let percentage = self.options.sample_size.as_f64().unwrap_or_default();
            if percentage == 0.0 {
                return Ok(None);
            }
            let sample =
                ReservoirSamplePercentage::new(percentage, seed).with_manager(ctx.env.buffer_manager.clone());
            return Ok(Some(BlockingSample::Percentage(sample)));
        }
        let size = self
            .options
            .sample_size
            .as_i128()
            .and_then(|size| usize::try_from(size).ok())
            .unwrap_or_default();
        if size == 0 {
            return Ok(None);
        }
        let sample = ReservoirSample::new(size, seed).with_manager(Some(ctx.env.buffer_manager.clone()));
        Ok(Some(BlockingSample::Rows(sample)))
    }
}

/// A row-count or a percentage reservoir sample (DuckDB's `BlockingSample`).
#[derive(Debug)]
pub enum BlockingSample {
    Rows(ReservoirSample),
    Percentage(ReservoirSamplePercentage),
}

impl BlockingSample {
    fn add_to_reservoir(&mut self, chunk: &DataChunk) -> Result<()> {
        match self {
            Self::Rows(sample) => sample.add_to_reservoir(chunk),
            Self::Percentage(sample) => sample.add_to_reservoir(chunk),
        }
    }

    fn get_chunk(&mut self) -> Result<Option<DataChunk>> {
        match self {
            Self::Rows(sample) => Ok(sample.get_chunk()),
            Self::Percentage(sample) => sample.get_chunk(),
        }
    }
}

impl PhysicalOperator for PhysicalReservoirSample {
    fn name(&self) -> &'static str {
        "RESERVOIR_SAMPLE"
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

    fn params_to_string(&self, estimated_cardinality: u64) -> RenderParams {
        let mut result = RenderParams::new();
        let size = self.options.sample_size.to_varchar().unwrap_or_default();
        let unit = if self.options.is_percentage { "%" } else { " rows" };
        result.insert("Sample Size".to_owned(), format!("{size}{unit}"));
        set_estimated_cardinality(&mut result, estimated_cardinality);
        result
    }
}

impl Sink for PhysicalReservoirSample {
    type Global = Mutex<Option<BlockingSample>>;
    type Local = ();

    fn global_sink_state(&self, ctx: &ExecutionContext) -> Result<Self::Global> {
        Ok(Mutex::new(self.new_sample(ctx)?))
    }

    fn local_sink_state(&self, _: &ExecutionContext, _: &Self::Global) -> Result<()> {
        Ok(())
    }

    fn sink(
        &self,
        _: &ExecutionContext,
        chunk: &DataChunk,
        global: &Self::Global,
        (): &mut (),
    ) -> Result<SinkResult> {
        let mut sample = global.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(sample) = sample.as_mut() else {
            return Ok(SinkResult::Finished);
        };
        sample.add_to_reservoir(chunk)?;
        Ok(SinkResult::NeedMoreInput)
    }

    fn combine(&self, _: &ExecutionContext, _: &Self::Global, (): ()) -> Result<()> {
        Ok(())
    }

    fn finalize(&self, _: &ExecutionContext, _: &mut Self::Global) -> Result<SinkFinalize> {
        Ok(SinkFinalize::Ready)
    }
}

impl Source for PhysicalReservoirSample {
    type Global = (SinkState, usize, AtomicUsize);
    type Local = ();

    fn global_source_state(&self, _: &ExecutionContext, sink: Option<&SinkState>) -> Result<Self::Global> {
        let sink = sink.ok_or_else(|| Error::internal("reservoir sample source without its sink state"))?;
        let sample = sink
            .downcast_ref::<Mutex<Option<BlockingSample>>>()
            .ok_or_else(|| Error::internal("reservoir sample sink state has the wrong type"))?;
        let count = match &mut *sample.lock().unwrap_or_else(PoisonError::into_inner) {
            Some(BlockingSample::Rows(sample)) => sample.active_sample_count(),
            Some(BlockingSample::Percentage(sample)) => sample.output_count()?,
            None => 0,
        };
        Ok((sink.clone(), count, AtomicUsize::new(0)))
    }

    fn local_source_state(&self, _: &ExecutionContext, _: &Self::Global) -> Result<()> {
        Ok(())
    }

    fn progress(&self, (_, count, done): &Self::Global) -> Option<f64> {
        Some(crate::operator::progress_fraction(
            done.load(Ordering::Relaxed),
            *count,
        ))
    }

    fn get_data(
        &self,
        _: &ExecutionContext,
        chunk: &mut DataChunk,
        (sink, _, done): &Self::Global,
        (): &mut (),
    ) -> Result<SourceResult> {
        let sample = sink
            .downcast_ref::<Mutex<Option<BlockingSample>>>()
            .ok_or_else(|| Error::internal("reservoir sample sink state has the wrong type"))?;
        let mut sample = sample.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(sample) = sample.as_mut() else {
            return Ok(SourceResult::Finished);
        };
        match sample.get_chunk()? {
            Some(result) => {
                done.fetch_add(result.len(), Ordering::Relaxed);
                chunk.set_columns(result.columns().to_vec(), result.len());
                Ok(SourceResult::HaveMoreOutput)
            }
            None => Ok(SourceResult::Finished),
        }
    }
}

/// Percentage SYSTEM sampling keeps whole chunks. Row-count SYSTEM and
/// percentage BERNOULLI sampling select individual rows.
#[derive(Debug)]
pub struct PhysicalStreamingSample {
    types: Vec<LogicalType>,
    method: SampleMethod,
    percentage: f64,
    system_rows: Option<(u64, SystemRowSample)>,
    seed: u64,
    repeatable: bool,
    children: [PhysicalRef; 1],
}

impl PhysicalStreamingSample {
    pub fn new(
        types: Vec<LogicalType>,
        options: &SampleOptions,
        child: PhysicalRef,
        rows: Option<u64>,
    ) -> Result<Self> {
        let seed = seed(options)?;
        let system_rows = rows.map(|n| {
            let phase = RandomEngine::new(seed).next_random();
            (n, SystemRowSample::new(options.sample_rate, phase))
        });
        Ok(Self {
            types,
            method: options.method,
            percentage: options.sample_size.as_f64().unwrap_or_default() / 100.0,
            seed,
            system_rows,
            repeatable: options.repeatable,
            children: [child],
        })
    }
}

impl PhysicalOperator for PhysicalStreamingSample {
    fn name(&self) -> &'static str {
        "STREAMING_SAMPLE"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[PhysicalRef] {
        &self.children
    }
    fn as_operator(&self) -> Option<&dyn ErasedOperator> {
        Some(self)
    }
    fn parallel_operator(&self) -> bool {
        // A systematic sample needs one counter for the entire input.
        self.system_rows.is_none() && !self.repeatable
    }

    fn params_to_string(&self, estimated_cardinality: u64) -> RenderParams {
        let mut result = RenderParams::new();
        let description = match self.system_rows {
            Some((rows, _)) => format!("System: {rows} rows"),
            None => format!("{}: {:.6}%", self.method.name(), 100.0 * self.percentage),
        };
        result.insert("Sample Method".to_owned(), description);
        set_estimated_cardinality(&mut result, estimated_cardinality);
        result
    }
}

#[derive(Debug)]
pub struct StreamingSampleState {
    random: RandomEngine,
    rows_seen: u64,
}

impl Operator for PhysicalStreamingSample {
    type Global = ();
    type Local = StreamingSampleState;

    fn global_operator_state(&self, _: &ExecutionContext) -> Result<()> {
        Ok(())
    }

    fn local_operator_state(&self, _: &ExecutionContext, (): &()) -> Result<StreamingSampleState> {
        let random = if self.parallel_operator() {
            RandomEngine::default()
        } else {
            RandomEngine::new(self.seed)
        };
        Ok(StreamingSampleState { random, rows_seen: 0 })
    }

    fn execute(
        &self,
        _: &ExecutionContext,
        input: &DataChunk,
        output: &mut DataChunk,
        (): &(),
        state: &mut StreamingSampleState,
    ) -> Result<OperatorResult> {
        let indices = 0..input.len() as u32;
        let selected: Vec<u32> = match (self.method, self.system_rows) {
            (SampleMethod::SystemSample, Some((_, sample))) => {
                let start = state.rows_seen;
                state.rows_seen += input.len() as u64;
                if sample.includes_all() {
                    output.set_columns(input.columns().to_vec(), input.len());
                    return Ok(OperatorResult::NeedMoreInput);
                }
                indices
                    .filter(|&i| sample.includes(start + u64::from(i)))
                    .collect()
            }
            (SampleMethod::SystemSample, None) => {
                if state.random.next_random() <= self.percentage {
                    output.set_columns(input.columns().to_vec(), input.len());
                }
                return Ok(OperatorResult::NeedMoreInput);
            }
            (SampleMethod::BernoulliSample, None) => indices
                .filter(|_| state.random.next_random() <= self.percentage)
                .collect(),
            _ => return Err(Error::internal("Unsupported sample method for streaming sample")),
        };
        if !selected.is_empty() {
            let count = selected.len();
            let sel = SelectionVector::new(selected);
            output.set_columns(
                input.columns().iter().map(|column| column.slice(&sel)).collect(),
                count,
            );
        }
        Ok(OperatorResult::NeedMoreInput)
    }
}
