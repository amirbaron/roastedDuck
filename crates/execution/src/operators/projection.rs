use std::sync::Arc;

use crate::operator::{expression_names, set_estimated_cardinality};
use roastedduck_common::Result;
use roastedduck_common::tree_renderer::RenderParams;
use roastedduck_planner::{Expression, ExpressionKind};
use roastedduck_types::{DataChunk, LogicalType};

use crate::operator::{ErasedOperator, PhysicalOperator, PhysicalRef};
use crate::{ExecutionContext, ExpressionExecutor, Operator, OperatorResult};

/// Computes one output column per expression.
#[derive(Debug)]
pub struct PhysicalProjection {
    types: Vec<LogicalType>,
    expressions: Arc<[Expression]>,
    children: [PhysicalRef; 1],
}

impl PhysicalProjection {
    /// The projected expressions (DuckDB's `select_list`).
    pub fn select_list(&self) -> &[Expression] {
        &self.expressions
    }

    pub fn new(types: Vec<LogicalType>, expressions: Vec<Expression>, child: PhysicalRef) -> Self {
        Self {
            types,
            expressions: expressions.into(),
            children: [child],
        }
    }
}

impl PhysicalOperator for PhysicalProjection {
    fn supports_external_input(&self) -> bool {
        true
    }
    fn name(&self) -> &'static str {
        "PROJECTION"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[PhysicalRef] {
        &self.children
    }
    fn passes_dictionary(&self, column: usize) -> bool {
        self.select_list().get(column).is_some_and(|expression| {
            matches!(&expression.kind, ExpressionKind::Reference(reference)
                if self.children[0].passes_dictionary(reference.index as usize))
        })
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
        result.insert("__projections__".to_owned(), expression_names(&self.expressions));
        set_estimated_cardinality(&mut result, estimated_cardinality);
        result
    }
}

impl Operator for PhysicalProjection {
    type Global = ();
    type Local = ExpressionExecutor;

    fn global_operator_state(&self, _: &ExecutionContext) -> Result<()> {
        Ok(())
    }

    fn local_operator_state(&self, _: &ExecutionContext, (): &()) -> Result<ExpressionExecutor> {
        ExpressionExecutor::try_new(Arc::clone(&self.expressions))
    }

    fn execute(
        &self,
        _: &ExecutionContext,
        input: &DataChunk,
        output: &mut DataChunk,
        (): &(),
        executor: &mut ExpressionExecutor,
    ) -> Result<OperatorResult> {
        executor.execute(input, output)?;
        Ok(OperatorResult::NeedMoreInput)
    }
}
