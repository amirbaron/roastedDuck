//! Table references the client builds itself.

use roastedduck_ast::{
    ExternalDependency, OrdinalityType, ParsedExpression, TableFunctionRef, TableRef, TableRefKind,
};
use std::any::Any;
use std::sync::Arc;

/// A call of one of the client's table functions, which gets `info` through its bind input.
pub fn function_call<T: Any + Send + Sync>(
    name: &str,
    arguments: Vec<ParsedExpression>,
    info: Arc<T>,
) -> TableRef {
    let mut table = roastedduck_parser::build::table_ref(TableRefKind::TableFunction(TableFunctionRef {
        function: Box::new(ParsedExpression::function(name, arguments)),
        column_name_alias: Vec::new(),
        with_ordinality: OrdinalityType::WithoutOrdinality,
    }));
    table.external_dependency = ExternalDependency::new(info);
    table
}
