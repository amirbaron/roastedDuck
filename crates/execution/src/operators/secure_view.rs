//! The boundary of a secure view (DuckDB 2.0.1's `PhysicalSecureView`): passes its input
//! through unchanged. Plans show this node with the view's name and the filters pushed into
//! it, never the operators inside it.

use roastedduck_common::Result;
use roastedduck_common::tree_renderer::RenderParams;
use roastedduck_types::{DataChunk, LogicalType};

use crate::operator::{ErasedOperator, PhysicalOperator, PhysicalRef, set_estimated_cardinality};
use crate::{ExecutionContext, Operator, OperatorResult};

/// Passes its input through.
#[derive(Debug)]
pub struct PhysicalSecureView {
    types: Vec<LogicalType>,
    view_name: roastedduck_common::ByteString,
    pushed_filters: Vec<roastedduck_common::ByteString>,
    children: [PhysicalRef; 1],
}

impl PhysicalSecureView {
    pub fn new(
        child: PhysicalRef,
        view_name: roastedduck_common::ByteString,
        pushed_filters: Vec<roastedduck_common::ByteString>,
    ) -> Self {
        Self {
            types: child.types().to_vec(),
            view_name,
            pushed_filters,
            children: [child],
        }
    }
}

impl PhysicalOperator for PhysicalSecureView {
    fn name(&self) -> &'static str {
        "SECURE_VIEW"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[PhysicalRef] {
        &self.children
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
    /// The operators inside the view are never shown (DuckDB's `HidesChildren`).
    fn explain_children(&self) -> &[PhysicalRef] {
        &[]
    }

    fn params_to_string(&self, estimated_cardinality: u64) -> RenderParams {
        let mut result = RenderParams::new();
        result.insert("View".to_owned(), self.view_name.clone());
        if !self.pushed_filters.is_empty() {
            result.insert(
                "Filters".to_owned(),
                roastedduck_common::ByteString::join(&self.pushed_filters, b"\n"),
            );
        }
        set_estimated_cardinality(&mut result, estimated_cardinality);
        result
    }
}

impl Operator for PhysicalSecureView {
    type Global = ();
    type Local = ();

    fn global_operator_state(&self, _: &ExecutionContext) -> Result<()> {
        Ok(())
    }

    fn local_operator_state(&self, _: &ExecutionContext, (): &()) -> Result<()> {
        Ok(())
    }

    fn execute(
        &self,
        _: &ExecutionContext,
        input: &DataChunk,
        output: &mut DataChunk,
        (): &(),
        (): &mut (),
    ) -> Result<OperatorResult> {
        output.set_columns(input.columns().to_vec(), input.len());
        Ok(OperatorResult::NeedMoreInput)
    }
}
