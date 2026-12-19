//! Invariants checked while restoring a syntax tree. The SQL parser
//! normally enforces these before building a node, but serialized input
//! can supply the node and its discriminants independently.

use std::collections::BTreeSet;

use roastedduck_serde::{DeserializePointee, Deserializer, Error, FieldId, Result};

use crate::{
    ExpressionType, JoinRefType, ParsedExpression, ParsedExpressionKind, QueryNode, QueryNodeKind,
    SubqueryType, TableRef, TableRefKind, WindowBoundary,
};

pub(crate) fn read_from_table(
    d: &mut dyn Deserializer,
    id: FieldId,
    tag: &'static str,
) -> Result<Box<TableRef>> {
    // SELECT without FROM is an empty table reference, not a missing node.
    Ok(d.read_property_with_default::<Option<Box<TableRef>>>(id, tag)?
        .unwrap_or_else(|| {
            Box::new(TableRef {
                alias: roastedduck_common::ByteString::default(),
                sample: None,
                query_location: None,
                query_location_length: 0,
                external_dependency: crate::ExternalDependency::default(),
                kind: TableRefKind::Empty,
            })
        }))
}

pub(crate) fn read_select_list(
    d: &mut dyn Deserializer,
    id: FieldId,
    tag: &'static str,
) -> Result<Vec<ParsedExpression>> {
    let reason = if tag == "select_list" {
        "missing select list expression"
    } else {
        "missing group expression"
    };
    read_list(d, id, tag, reason)
}

pub(crate) fn read_list<T: DeserializePointee>(
    d: &mut dyn Deserializer,
    id: FieldId,
    tag: &'static str,
    reason: &str,
) -> Result<Vec<T>> {
    let values: Vec<Option<T>> = d.read_property_with_default(id, tag)?;
    values
        .into_iter()
        .map(|v| v.ok_or_else(|| Error::serialization(format!("Failed to deserialize query node: {reason}"))))
        .collect()
}

pub(crate) fn read_required<T: DeserializePointee>(
    d: &mut dyn Deserializer,
    id: FieldId,
    tag: &'static str,
) -> Result<Box<T>> {
    let item: Option<Box<T>> = d.read_property_with_default(id, tag)?;
    item.ok_or_else(|| {
        Error::serialization(match tag {
            "expr" => "Failed to deserialize BASE_TABLE table reference: missing AT expression",
            "subquery" => "Failed to deserialize SUBQUERY: missing subquery",
            _ => "Failed to deserialize FUNCTION expression: missing child expression",
        })
    })
}

pub(crate) fn verify_group_sets(sets: &[BTreeSet<u64>], count: usize) -> Result<()> {
    if sets
        .iter()
        .any(|set| set.last().is_some_and(|&index| index >= count as u64))
    {
        return Err(Error::serialization(
            "Grouping set refers to a group that does not exist",
        ));
    }
    Ok(())
}

pub(crate) fn verify_collection(present: bool) -> Result<()> {
    if !present {
        return Err(Error::serialization("ColumnDataRef is missing its collection"));
    }
    Ok(())
}

fn is_comparison(ty: ExpressionType) -> bool {
    use ExpressionType as E;
    matches!(
        ty,
        E::CompareEqual
            | E::CompareNotequal
            | E::CompareLessthan
            | E::CompareGreaterthan
            | E::CompareLessthanorequalto
            | E::CompareGreaterthanorequalto
            | E::CompareDistinctFrom
            | E::CompareNotDistinctFrom
    )
}

fn valid_operator(ty: ExpressionType, children: usize) -> bool {
    use ExpressionType as E;
    match ty {
        E::CompareIn | E::CompareNotIn => children >= 2,
        E::OperatorUnpack | E::OperatorTry | E::OperatorNot | E::OperatorIsNull | E::OperatorIsNotNull => {
            children == 1
        }
        E::GroupingFunction | E::ArrayConstructor => true,
        E::OperatorCoalesce => children >= 1,
        E::ArrayExtract | E::StructExtract => children == 2,
        E::ArraySlice => matches!(children, 3 | 4),
        _ => is_comparison(ty) && children == 2,
    }
}

fn needs_offset(boundary: WindowBoundary) -> bool {
    use WindowBoundary as W;
    matches!(
        boundary,
        W::ExprPrecedingRows
            | W::ExprPrecedingRange
            | W::ExprPrecedingGroups
            | W::ExprFollowingRows
            | W::ExprFollowingRange
            | W::ExprFollowingGroups
    )
}

impl ParsedExpression {
    pub(crate) fn verify_deserialized(&self) -> Result<()> {
        use ParsedExpressionKind as K;
        let ty = self.expression_type;
        let invalid = |reason: &str| {
            Error::serialization(format!(
                "Failed to deserialize {} expression: {reason}",
                self.expression_class().name()
            ))
        };
        match &self.kind {
            K::ColumnRef(column) if column.column_names.is_empty() => return Err(invalid("no column names")),
            K::Comparison(_) if !is_comparison(ty) => {
                return Err(invalid(&format!("invalid comparison type {}", ty.name())));
            }
            K::Conjunction(expr) => {
                if !matches!(ty, ExpressionType::ConjunctionAnd | ExpressionType::ConjunctionOr) {
                    return Err(invalid(&format!("invalid conjunction type {}", ty.name())));
                }
                if expr.children.is_empty() {
                    return Err(invalid("no children"));
                }
            }
            K::Operator(expr) if !valid_operator(ty, expr.children.len()) => {
                return Err(invalid(&format!(
                    "invalid operator type {} for {} children",
                    ty.name(),
                    expr.children.len()
                )));
            }
            K::Case(expr) if expr.case_checks.is_empty() => return Err(invalid("no WHEN clauses")),
            K::Function(expr) if expr.is_operator && expr.distinct => {
                return Err(invalid("an operator cannot be DISTINCT"));
            }
            K::Subquery(expr) => {
                if (expr.subquery_type == SubqueryType::Any) != expr.child.is_some() {
                    return Err(invalid("a child is required for, and only for, ANY subqueries"));
                }
                if expr.subquery_type == SubqueryType::Invalid {
                    return Err(invalid("invalid subquery type"));
                }
            }
            K::Window(expr) => {
                if matches!(
                    expr.start,
                    WindowBoundary::Invalid | WindowBoundary::UnboundedFollowing
                ) {
                    return Err(invalid("invalid frame start boundary"));
                }
                if expr.end == WindowBoundary::Invalid {
                    return Err(invalid("invalid frame end boundary"));
                }
                if needs_offset(expr.start) && expr.start_expr.is_none() {
                    return Err(invalid("missing frame start expression"));
                }
                if needs_offset(expr.end) && expr.end_expr.is_none() {
                    return Err(invalid("missing frame end expression"));
                }
            }
            K::LambdaRef(_) => return Err(invalid("lambda references cannot be deserialized")),
            _ => {}
        }
        Ok(())
    }
}

impl TableRef {
    pub(crate) fn verify_deserialized(&self) -> Result<()> {
        let invalid = |reason: &str| {
            Error::serialization(format!(
                "Failed to deserialize {} table reference: {reason}",
                self.table_reference_type().name()
            ))
        };
        match &self.kind {
            TableRefKind::Join(join)
                if join.ref_type == JoinRefType::Regular
                    && join.condition.is_none()
                    && join.using_columns.is_empty() =>
            {
                Err(invalid("a regular join requires a condition or USING columns"))
            }
            TableRefKind::Pivot(pivot) if pivot.pivots.is_empty() => {
                Err(invalid("no PIVOT or UNPIVOT columns"))
            }
            TableRefKind::TableFunction(table)
                if !matches!(table.function.kind, ParsedExpressionKind::Function(_)) =>
            {
                Err(invalid("the table function must be a function expression"))
            }
            _ => Ok(()),
        }
    }
}

impl QueryNode {
    pub(crate) fn verify_deserialized(&self) -> Result<()> {
        if let QueryNodeKind::Select(node) = &self.kind
            && node.select_list.is_empty()
        {
            return Err(Error::serialization(
                "Failed to deserialize query node: empty select list",
            ));
        }
        Ok(())
    }
}
