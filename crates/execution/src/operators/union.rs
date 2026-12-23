use roastedduck_types::LogicalType;

use crate::operator::{PhysicalOperator, PhysicalRef};

/// `UNION ALL` (DuckDB's `PhysicalUnion`): has no state of its own; the executor runs
/// each input in its own pipeline feeding the operators above and the same sink.
#[derive(Debug)]
pub struct PhysicalUnion {
    types: Vec<LogicalType>,
    children: Vec<PhysicalRef>,
    allow_out_of_order: bool,
}

impl PhysicalUnion {
    pub fn new(types: Vec<LogicalType>, children: Vec<PhysicalRef>, allow_out_of_order: bool) -> Self {
        Self {
            types,
            children,
            allow_out_of_order,
        }
    }

    /// Whether the inputs may run at the same time. Otherwise each input, with everything
    /// it is computed from, runs after the inputs before it.
    pub fn allow_out_of_order(&self) -> bool {
        self.allow_out_of_order
    }
}

impl PhysicalOperator for PhysicalUnion {
    fn name(&self) -> &'static str {
        "UNION"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[PhysicalRef] {
        &self.children
    }
    fn is_union(&self) -> bool {
        true
    }
}
