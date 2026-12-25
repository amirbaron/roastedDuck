//! Aggregates with their own windowed evaluation (DuckDB's
//! `window_custom_aggregator.cpp`), e.g. holistic aggregates like `quantile`.

use std::any::Any;
use std::fmt;

use roastedduck_common::{Error, Result};
use roastedduck_function::aggregate::{
    WindowAggregate, WindowFrame, WindowFrames, WindowPartitionInput, WindowStates,
};
use roastedduck_types::{ValidityMask, Vector};

use super::aggregator::{WindowAggregator, evaluate_subframes, init_subframes};
use super::boundaries_state::WindowBounds;
use super::collection::WindowCollection;
use super::mask::WindowMask;

/// Whether the aggregate has a windowed evaluation usable here (DuckDB's `CanAggregate`; the
/// aggregation mode is always `WINDOW`).
pub(crate) fn can_aggregate(aggregator: &WindowAggregator, has_arg_orders: bool) -> bool {
    aggregator.function.ops.window().is_some() && !has_arg_orders && !aggregator.distinct
}

fn window(aggregator: &WindowAggregator) -> Result<&dyn WindowAggregate> {
    aggregator
        .function
        .ops
        .window()
        .ok_or_else(|| Error::internal("custom window aggregate without a windowed evaluation"))
}

/// The partition data and shared state of a hash group.
pub(crate) struct CustomGlobalState {
    /// The argument columns of the whole hash group.
    inputs: Vec<Vector>,
    count: usize,
    filter_packed: ValidityMask,
    state: Box<dyn Any + Send + Sync>,
}

/// A thread's state, used for all of its evaluations.
pub(crate) struct CustomLocalState {
    state: Box<dyn Any + Send>,
    frames: Vec<WindowFrame>,
}

impl CustomGlobalState {
    /// Collects the partition input (DuckDB's `Finalize`).
    pub(crate) fn new(
        aggregator: &WindowAggregator,
        collection: &WindowCollection,
        filter_mask: &WindowMask,
    ) -> Result<Self> {
        let count = collection.size();
        let inputs = aggregator
            .child_idx
            .iter()
            .map(|&column| collection.column(column).clone())
            .collect();
        let filter_packed = if filter_mask.is_all_valid() {
            ValidityMask::all_valid()
        } else {
            let words = (0..count.div_ceil(64))
                .map(|entry| filter_mask.entry(entry))
                .collect();
            ValidityMask::from_words(words)
        };
        Ok(Self {
            inputs,
            count,
            filter_packed,
            state: window(aggregator)?.partition_state(),
        })
    }

    /// Evaluates the aggregate for every row (DuckDB's `Evaluate`).
    pub(crate) fn evaluate(
        &self,
        aggregator: &WindowAggregator,
        local: &mut CustomLocalState,
        bounds: &WindowBounds,
        count: usize,
        row_idx: usize,
    ) -> Result<Vector> {
        let mut frames = WindowFrames::with_capacity(count, local.frames.len());
        evaluate_subframes(
            bounds,
            aggregator.exclude_mode,
            count,
            row_idx,
            &mut local.frames,
            |_, subframes| {
                frames.push(subframes);
                Ok(())
            },
        )?;
        let mut result = Vector::flat(aggregator.result_type.clone(), count);
        window(aggregator)?.evaluate(
            aggregator.input(),
            &WindowPartitionInput {
                inputs: &self.inputs,
                count: self.count,
                filter_mask: &self.filter_packed,
            },
            WindowStates {
                partition: self.state.as_ref(),
                thread: local.state.as_mut(),
            },
            &frames,
            &mut result,
        )?;
        Ok(result)
    }
}

impl CustomLocalState {
    pub(crate) fn new(aggregator: &WindowAggregator) -> Result<Self> {
        Ok(Self {
            state: window(aggregator)?.thread_state(),
            frames: init_subframes(aggregator.exclude_mode),
        })
    }
}

impl fmt::Debug for CustomGlobalState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CustomGlobalState")
            .field("count", &self.count)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for CustomLocalState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CustomLocalState").finish_non_exhaustive()
    }
}
