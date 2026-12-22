//! Binding what goes to a server as if it ran here: its result shall be the same.

use std::sync::Arc;

use roastedduck_ast::{CreateInfo, QueryNode};
use roastedduck_common::{ByteString, Result};
use roastedduck_types::LogicalType;

use crate::binder::query_node::bind_node;
use crate::binder::statement::bind_create_table_info;
use crate::binder::{BindScope, Binder};
use crate::context::ClientContext;

/// The columns of the result of a query.
#[derive(Clone, Debug, Default)]
pub struct BoundQuery {
    pub names: Vec<ByteString>,
    pub types: Vec<LogicalType>,
}

/// The names and types that the result of `node` would have.
pub fn bind_query(context: &Arc<ClientContext>, mut node: QueryNode) -> Result<BoundQuery> {
    let mut binder = Binder::new(context.clone())?;
    let bound = bind_node(&mut BindScope::root(&mut binder), &mut node)?;
    Ok(BoundQuery {
        names: bound.names,
        types: bound.types,
    })
}

/// The definition of a new table with its catalog, schema and columns as they would be, those
/// of a `CREATE TABLE AS` included.
pub fn bind_new_table(context: &Arc<ClientContext>, info: CreateInfo) -> Result<CreateInfo> {
    let mut binder = Binder::new(context.clone())?;
    let (bound, _) = bind_create_table_info(&mut BindScope::root(&mut binder), info)?;
    Ok(bound.info)
}
