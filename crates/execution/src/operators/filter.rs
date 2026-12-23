use std::sync::Arc;

use crate::operator::set_estimated_cardinality;
use roastedduck_common::Result;
use roastedduck_common::tree_renderer::RenderParams;
use roastedduck_planner::Expression;
use roastedduck_types::{DataChunk, LogicalType, SelectionVector, Vector};

use crate::operator::{ErasedOperator, PhysicalOperator, PhysicalRef};
use crate::{ExecutionContext, ExpressionExecutor, Operator, OperatorResult};

/// Keeps the rows for which the predicate is true (DuckDB's `PhysicalFilter`).
#[derive(Debug)]
pub struct PhysicalFilter {
    types: Vec<LogicalType>,
    /// One expression: the conjunction of all filter expressions.
    predicate: Arc<[Expression]>,
    children: [PhysicalRef; 1],
}

impl PhysicalFilter {
    pub fn new(types: Vec<LogicalType>, predicate: Expression, child: PhysicalRef) -> Self {
        Self {
            types,
            predicate: Arc::new([predicate]),
            children: [child],
        }
    }
}

impl PhysicalOperator for PhysicalFilter {
    fn supports_external_input(&self) -> bool {
        true
    }
    fn name(&self) -> &'static str {
        "FILTER"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[PhysicalRef] {
        &self.children
    }
    fn passes_dictionary(&self, column: usize) -> bool {
        self.children[0].passes_dictionary(column)
    }
    fn preallocate_output(&self) -> bool {
        false
    }
    fn as_operator(&self) -> Option<&dyn ErasedOperator> {
        Some(self)
    }
    fn parallel_operator(&self) -> bool {
        true
    }

    fn params_to_string(&self, estimated_cardinality: u64) -> RenderParams {
        let mut result = RenderParams::new();
        result.insert("__expression__".to_owned(), self.predicate[0].name());
        set_estimated_cardinality(&mut result, estimated_cardinality);
        result
    }
}

/// Thread-local filter state: the predicate executor and a reusable selection buffer.
#[derive(Debug)]
pub struct FilterState {
    executor: ExpressionExecutor,
    selection: Vec<u32>,
}

impl FilterState {
    pub(crate) fn new(predicate: &Arc<[Expression]>) -> Result<Self> {
        Ok(Self {
            executor: ExpressionExecutor::try_new(Arc::clone(predicate))?,
            selection: Vec::new(),
        })
    }

    /// Puts the rows of `input` for which the predicate is true in `output`.
    pub(crate) fn apply(&mut self, input: &DataChunk, output: &mut DataChunk) -> Result<()> {
        let passed = self.executor.select(input, &mut self.selection)?;
        if passed == input.len() {
            output.set_columns(input.columns().to_vec(), passed);
        } else {
            let sel = SelectionVector::new(std::mem::take(&mut self.selection));
            output.set_columns(Vector::slice_all(input.columns(), &sel), passed);
        }
        Ok(())
    }
}

impl Operator for PhysicalFilter {
    type Global = ();
    type Local = FilterState;

    fn combines_small_chunks(&self) -> bool {
        true
    }

    fn global_operator_state(&self, _: &ExecutionContext) -> Result<()> {
        Ok(())
    }

    fn local_operator_state(&self, _: &ExecutionContext, (): &()) -> Result<FilterState> {
        FilterState::new(&self.predicate)
    }

    fn execute(
        &self,
        _: &ExecutionContext,
        input: &DataChunk,
        output: &mut DataChunk,
        (): &(),
        state: &mut FilterState,
    ) -> Result<OperatorResult> {
        state.apply(input, output)?;
        Ok(OperatorResult::NeedMoreInput)
    }
}
