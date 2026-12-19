//! Hand-written query nodes: `SetOperationNode`, whose serialized form depends on the
//! target version, the legacy `CTENode`, and `CommonTableExpressionInfo`, whose body is a
//! `query_node` from v2.0.0 and a `query` select statement before.

use roastedduck_serde::{
    DeserializeObject, Deserializer, Error, Result, SerializeObject, Serializer, required,
};

use crate::visit::{VisitorMut, walk_table_ref};
use crate::{
    CommonTableExpressionMap, CteMaterialize, ParsedExpression, QueryNode, QueryNodeKind, SelectStatement,
    SetOperationType, TableRef, TableRefKind,
};
use roastedduck_common::{ByteString, CaseInsensitiveMap};
use roastedduck_serde::StorageVersion;

/// The serialization version that writes all children of a set operation in one list.
const CHILD_LIST_VERSION: roastedduck_serde::StorageVersion = roastedduck_serde::StorageVersion::V1_5_0;

/// `UNION`, `EXCEPT`, `INTERSECT` (and `UNION BY NAME`) over two or more queries
/// (DuckDB's `SetOperationNode`).
#[derive(Clone, Debug, PartialEq)]
pub struct SetOperationNode {
    /// `UNION`, `UNION BY NAME`, `EXCEPT` or `INTERSECT`.
    pub setop_type: SetOperationType,
    /// `ALL` (keep duplicates).
    pub setop_all: bool,
    /// The operands, at least two.
    pub children: Vec<QueryNode>,
}

/// The changes C++ `Copy()` makes to a tree: join, pivot and empty table refs come out
/// without query location and sample (and, for empty ones, alias).
///
/// It matters because DuckDB writes old-version set operations from copies of their
/// operands (`SerializeChildNode`), so those properties are missing from its output.
struct CopyLikeDuckDb;

impl VisitorMut for CopyLikeDuckDb {
    fn visit_table_ref(&mut self, table_ref: &mut TableRef) {
        match table_ref.kind {
            TableRefKind::Join(_) | TableRefKind::Pivot(_) => {
                table_ref.query_location = None;
                table_ref.sample = None;
            }
            TableRefKind::Empty => {
                table_ref.alias.clear();
                table_ref.query_location = None;
                table_ref.sample = None;
            }
            _ => {}
        }
        walk_table_ref(self, table_ref);
    }
}

/// A copy of `node` as C++ `QueryNode::Copy` makes it.
fn duckdb_copy(node: &QueryNode) -> QueryNode {
    let mut copy = node.clone();
    CopyLikeDuckDb.visit_query_node(&mut copy);
    copy
}

impl SetOperationNode {
    /// The operands after the first as one node, for readers that only know binary set
    /// operations (DuckDB's `SerializeChildNode(serializer, 1)`): a balanced tree of set
    /// operations of this kind over copies of the operands.
    fn folded_right_operand(&self) -> Option<QueryNode> {
        let mut nodes: Vec<QueryNode> = self.children.iter().skip(1).map(duckdb_copy).collect();
        while nodes.len() > 1 {
            let mut merged = Vec::with_capacity(nodes.len().div_ceil(2));
            let mut pending = nodes.into_iter();
            while let Some(left) = pending.next() {
                match pending.next() {
                    Some(right) => merged.push(QueryNode {
                        modifiers: Vec::new(),
                        cte_map: CommonTableExpressionMap::default(),
                        kind: QueryNodeKind::SetOperation(Self {
                            setop_type: self.setop_type,
                            setop_all: self.setop_all,
                            children: vec![left, right],
                        }),
                    }),
                    None => merged.push(left),
                }
            }
            nodes = merged;
        }
        nodes.pop()
    }
}

impl SerializeObject for SetOperationNode {
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        serializer.write_property(200, "setop_type", &self.setop_type)?;
        let child_list = serializer.should_serialize(CHILD_LIST_VERSION);
        if child_list {
            let none: Option<Box<QueryNode>> = None;
            serializer.write_property_with_default(201, "left", &none)?;
            serializer.write_property_with_default(202, "right", &none)?;
        } else {
            let Some(left) = self.children.first().filter(|_| self.children.len() >= 2) else {
                return Err(Error::serialization(
                    "SetOperationNode must have at least two children",
                ));
            };
            let left = Some(Box::new(duckdb_copy(left)));
            serializer.write_property_with_default(201, "left", &left)?;
            let right = self.folded_right_operand().map(Box::new);
            serializer.write_property_with_default(202, "right", &right)?;
        }
        serializer.write_property_with_explicit_default(203, "setop_all", &self.setop_all, &true)?;
        if child_list {
            serializer.write_property_with_default(204, "children", &self.children)?;
        }
        Ok(())
    }
}

impl DeserializeObject for SetOperationNode {
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        let setop_type = deserializer.read_property(200, "setop_type")?;
        let left: Option<Box<QueryNode>> = deserializer.read_property_with_default(201, "left")?;
        let right: Option<Box<QueryNode>> = deserializer.read_property_with_default(202, "right")?;
        let setop_all = deserializer.read_property_with_explicit_default(203, "setop_all", true)?;
        let children: Vec<Option<QueryNode>> = deserializer.read_property_with_default(204, "children")?;
        let children = children
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| Error::serialization("SetOperationNode children cannot be NULL"))?;
        let children = match (left, right, children.is_empty()) {
            (Some(left), Some(right), true) => vec![*left, *right],
            (None, None, false) => children,
            _ => {
                return Err(Error::serialization(
                    "Error deserializing SetOperationNode - left/right or children must be set",
                ));
            }
        };
        if children.len() < 2 {
            return Err(Error::serialization(
                "SetOperationNode must have at least two children",
            ));
        }
        if children.len() > 2
            && !matches!(
                setop_type,
                SetOperationType::Union | SetOperationType::UnionByName
            )
        {
            return Err(Error::serialization(
                "SetOperationNode must have exactly two children, except for UNION",
            ));
        }
        if setop_type == SetOperationType::None {
            return Err(Error::serialization(
                "SetOperationNode must have a set operation type",
            ));
        }
        Ok(Self {
            setop_type,
            setop_all,
            children,
        })
    }
}

/// Reads the members of a legacy `CTE_NODE` and returns the query it wraps: CTEs now
/// live in the query's `cte_map`, so DuckDB discards the wrapper on load.
pub(crate) fn read_legacy_cte_node(deserializer: &mut dyn Deserializer) -> Result<QueryNode> {
    deserializer.read_property_with_default::<roastedduck_common::ByteString>(200, "cte_name")?;
    deserializer.read_property_with_default::<Option<Box<QueryNode>>>(201, "query")?;
    let child = deserializer.read_property_with_default(202, "child")?;
    deserializer.read_property_with_default::<Vec<roastedduck_common::ByteString>>(203, "aliases")?;
    deserializer.read_property_with_explicit_default(
        204,
        "materialized",
        CteMaterialize::CteMaterializeDefault,
    )?;
    required::<Box<QueryNode>>(child, "CTENode", "child").map(|child| *child)
}

/// A common table expression (DuckDB's `CommonTableExpressionInfo`).
#[derive(Clone, Debug, PartialEq)]
pub struct CommonTableExpressionInfo {
    /// `aliases` (property 100): the column names.
    pub aliases: Vec<ByteString>,
    /// The body (`query_node`, property 105, from v2.0.0; the node of the `query` select
    /// statement, property 101, before). A data-modifying CTE has a DML query node.
    pub query_node: Box<QueryNode>,
    /// `materialized` (property 102).
    pub materialized: CteMaterialize,
    /// `key_targets` (property 103): `USING KEY (...)` of a recursive CTE.
    pub key_targets: Vec<ParsedExpression>,
    /// `payload_aggregates` (property 104): aggregates of a `USING KEY` recursive CTE.
    pub payload_aggregates: Vec<ParsedExpression>,
    /// `is_trigger_generated` (not serialized): a CTE of a trigger expansion, which may
    /// modify data below the top level.
    pub is_trigger_generated: bool,
}

impl CommonTableExpressionInfo {
    /// `GetQueryForSerialization`: the body as the select statement older versions store;
    /// data-modifying CTEs need v2.0.0.
    fn query_for_serialization(&self) -> Result<Option<Box<SelectStatement>>> {
        if !matches!(
            self.query_node.kind,
            QueryNodeKind::Select(_) | QueryNodeKind::SetOperation(_) | QueryNodeKind::RecursiveCte(_)
        ) {
            return Err(Error::serialization(
                "Side-effecting CTEs require storage version v2.0.0 or higher and cannot be serialized to older \
                 storage formats",
            ));
        }
        Ok(Some(Box::new(SelectStatement {
            node: self.query_node.clone(),
            named_param_map: CaseInsensitiveMap::default(),
        })))
    }
}

impl SerializeObject for CommonTableExpressionInfo {
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        serializer.write_property_with_default(100, "aliases", &self.aliases)?;
        let v2 = serializer.should_serialize(StorageVersion::V2_0_0);
        if !v2 {
            serializer.write_property_with_default(101, "query", &self.query_for_serialization()?)?;
        }
        let materialized = if serializer.should_serialize(StorageVersion::V1_5_0) {
            self.materialized
        } else {
            CteMaterialize::CteMaterializeDefault
        };
        serializer.write_property(102, "materialized", &materialized)?;
        serializer.write_property_with_default(103, "key_targets", &self.key_targets)?;
        serializer.write_property_with_default(104, "payload_aggregates", &self.payload_aggregates)?;
        if v2 {
            serializer.write_property_with_default(105, "query_node", &Some(self.query_node.clone()))?;
        }
        Ok(())
    }
}

impl DeserializeObject for CommonTableExpressionInfo {
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        let aliases = deserializer.read_property_with_default(100, "aliases")?;
        let query: Option<Box<SelectStatement>> = deserializer.read_property_with_default(101, "query")?;
        let materialized = deserializer.read_property(102, "materialized")?;
        let key_targets = deserializer.read_property_with_default(103, "key_targets")?;
        let payload_aggregates = deserializer.read_property_with_default(104, "payload_aggregates")?;
        let query_node: Option<Box<QueryNode>> =
            deserializer.read_property_with_default(105, "query_node")?;
        let query_node = match (query_node, query) {
            (Some(node), _) => node,
            (None, Some(query)) => query.node,
            (None, None) => {
                return Err(Error::serialization(
                    "Failed to deserialize CommonTableExpressionInfo: no query",
                ));
            }
        };
        Ok(Self {
            aliases,
            query_node,
            materialized,
            key_targets,
            payload_aggregates,
            is_trigger_generated: false,
        })
    }
}

roastedduck_serde::impl_pointee_serde!(CommonTableExpressionInfo);
