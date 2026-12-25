//! Filters of a plan as the nodes of `duckdb._sources`, for a source to apply.
//!
//! A filter a source accepts leaves the plan, so only one that the nodes carry exactly is
//! translated; every other one is refused and stays.

use super::filter_nodes;
use crate::error::Result;
use crate::python::text;
use crate::to_python::Reader;
use pyo3::prelude::*;
use pyo3::types::{PyList, PyString, PyTuple};
use roastedduck_arrow::ffi::ArrowSchema;
use roastedduck_ast::ExpressionType;
use roastedduck_common::ByteString;
use roastedduck_function::StructExtractBindData;
use roastedduck_planner::expression::{BoundFunctionExpression, Expression, ExpressionKind};
use roastedduck_types::{Date, LogicalType, LogicalTypeId as Id, Timestamp, Value};
use std::collections::{HashMap, HashSet};

/// A column a filter can name.
#[derive(Clone, Debug)]
struct Column {
    name: ByteString,
    kind: LogicalType,
    /// Whether the name stands for this column alone, in the source and at every depth.
    nameable: bool,
}

/// The columns of a source as its filters name them.
#[derive(Clone, Debug, Default)]
pub struct PredicateColumns(Vec<Column>);

impl PredicateColumns {
    pub fn new(names: &[ByteString], types: &[LogicalType]) -> Self {
        let mut counts: HashMap<&ByteString, usize> = HashMap::new();
        for name in names {
            *counts.entry(name).or_default() += 1;
        }
        Self(
            names
                .iter()
                .zip(types)
                .map(|(name, kind)| Column {
                    name: name.clone(),
                    kind: kind.clone(),
                    nameable: counts[name] == 1,
                })
                .collect(),
        )
    }

    /// The columns under the names of the Arrow schema, which has one field for each type.
    pub fn of_schema(schema: &ArrowSchema, types: &[LogicalType]) -> Self {
        // SAFETY: the schema of a producer that follows the C data interface.
        let (names, fields) = unsafe {
            (
                super::source::column_names(schema),
                schema.child_schemas().collect::<Vec<_>>(),
            )
        };
        let mut columns = Self::new(&names, types);
        for (column, field) in columns.0.iter_mut().zip(fields) {
            column.nameable = column.nameable && has_field_names(field, &column.kind);
        }
        columns
    }

    fn resolve(&self, index: u64) -> Option<&Column> {
        self.0
            .get(usize::try_from(index).ok()?)
            .filter(|column| column.nameable)
    }
}

/// Whether the fields of a struct have the names, each once, that its type has.
fn has_field_names(field: &ArrowSchema, kind: &LogicalType) -> bool {
    if kind.id() != Id::Struct {
        return true;
    }
    let fields = kind.struct_children().unwrap_or_default();
    // SAFETY: as in `of_schema`; a dictionary-encoded field has its values' schema.
    let (node, children) = unsafe {
        let node = field.dictionary.as_ref().unwrap_or(field);
        if node.format_str() != "+s" {
            return false;
        }
        (node, node.child_schemas().collect::<Vec<_>>())
    };
    if usize::try_from(node.n_children) != Ok(fields.len()) {
        return false;
    }
    let mut seen = HashSet::new();
    children.into_iter().zip(fields).all(|(child, (expected, kind))| {
        // SAFETY: as above.
        let name = unsafe { child.name_string() };
        !name.is_empty() && name == *expected && has_field_names(child, kind) && seen.insert(name)
    })
}

/// The filter as nodes; `None` when they do not carry it exactly. `column_ids` has the scanned
/// columns, which the column references of the filter point into.
pub fn translate<'py>(
    py: Python<'py>,
    filter: &Expression,
    columns: &PredicateColumns,
    column_ids: &[u64],
) -> Result<Option<Bound<'py, PyAny>>> {
    let walker = Walker {
        nodes: filter_nodes(py)?,
        columns,
        column_ids,
    };
    walker.predicate(filter)
}

struct Walker<'a, 'py> {
    nodes: Bound<'py, PyAny>,
    columns: &'a PredicateColumns,
    column_ids: &'a [u64],
}

/// `None` means refused.
type Node<'py> = Result<Option<Bound<'py, PyAny>>>;

/// Takes the value of a node, or refuses the filter around it.
macro_rules! some {
    ($value:expr) => {
        match $value {
            Some(value) => value,
            None => return Ok(None),
        }
    };
}

impl<'py> Walker<'_, 'py> {
    fn node(&self, class: &str, fields: impl pyo3::call::PyCallArgs<'py>) -> Node<'py> {
        Ok(Some(self.nodes.getattr(class)?.call1(fields)?))
    }

    fn predicate(&self, expression: &Expression) -> Node<'py> {
        roastedduck_common::stack::grow(|| match &expression.kind {
            ExpressionKind::Conjunction(conjunction) => {
                let operator = match expression.expression_type {
                    ExpressionType::ConjunctionAnd => "AND",
                    ExpressionType::ConjunctionOr => "OR",
                    _ => return Ok(None),
                };
                let mut children = conjunction.children.iter();
                let mut folded = some!(self.predicate(some!(children.next()))?);
                for child in children {
                    let next = some!(self.predicate(child)?);
                    folded = some!(self.node("Binary", (operator, folded, next))?);
                }
                Ok(Some(folded))
            }
            ExpressionKind::Operator(operator) => {
                self.operator(expression.expression_type, &operator.children)
            }
            ExpressionKind::Comparison(comparison) => {
                self.comparison(expression.expression_type, &comparison.left, &comparison.right)
            }
            ExpressionKind::Between(between) => {
                let lower_operator = some!(comparison_operator(between.lower_comparison_type()));
                let upper_operator = some!(comparison_operator(between.upper_comparison_type()));
                let (column, kind) = some!(self.column(&between.input)?);
                let lower = some!(self.constant(&between.lower, &kind)?);
                let upper = some!(self.constant(&between.upper, &kind)?);
                let lower = some!(self.node("Binary", (lower_operator, &column, lower))?);
                let upper = some!(self.node("Binary", (upper_operator, &column, upper))?);
                self.node("Binary", ("AND", lower, upper))
            }
            _ => Ok(None),
        })
    }

    fn operator(&self, operator: ExpressionType, children: &[Expression]) -> Node<'py> {
        match (operator, children) {
            (ExpressionType::OperatorNot, [child]) => {
                let child = some!(self.predicate(child)?);
                self.node("Unary", ("NOT", child))
            }
            (ExpressionType::OperatorIsNull | ExpressionType::OperatorIsNotNull, [child]) => {
                let name = if operator == ExpressionType::OperatorIsNull {
                    "IS NULL"
                } else {
                    "IS NOT NULL"
                };
                let (column, _) = some!(self.column(child)?);
                self.node("Postfix", (name, column))
            }
            (ExpressionType::CompareIn | ExpressionType::CompareNotIn, [value, candidates @ ..])
                if !candidates.is_empty() =>
            {
                let (column, kind) = some!(self.column(value)?);
                let list = PyList::empty(column.py());
                for candidate in candidates {
                    list.append(some!(self.constant(candidate, &kind)?))?;
                }
                let membership = some!(self.node("In", (column, list))?);
                if operator == ExpressionType::CompareNotIn {
                    return self.node("Unary", ("NOT", membership));
                }
                Ok(Some(membership))
            }
            _ => Ok(None),
        }
    }

    fn comparison(&self, operator: ExpressionType, left: &Expression, right: &Expression) -> Node<'py> {
        let is_constant = |expression: &Expression| matches!(expression.kind, ExpressionKind::Constant(_));
        if is_constant(left) && !is_constant(right) {
            return self.comparison(flipped(operator), right, left);
        }
        let name = some!(comparison_operator(operator));
        let (column, kind) = some!(self.column(left)?);
        let constant = some!(self.constant(right, &kind)?);
        self.node("Binary", (name, column, constant))
    }

    /// A column, or a field of a struct column at any depth, and its type.
    fn column(&self, expression: &Expression) -> Result<Option<(Bound<'py, PyAny>, LogicalType)>> {
        let py = self.nodes.py();
        let mut path = Vec::new();
        let mut current = expression;
        while let ExpressionKind::Function(function) = &current.kind {
            path.push(some!(struct_field(function)));
            current = &function.children[0];
        }
        let ExpressionKind::ColumnRef(reference) = &current.kind else {
            return Ok(None);
        };
        if reference.depth != 0 {
            return Ok(None);
        }
        let position = usize::try_from(reference.binding.column_index).ok();
        let index = some!(position.and_then(|position| self.column_ids.get(position)));
        let column = some!(self.columns.resolve(*index));
        if column.kind != current.return_type {
            return Ok(None);
        }
        let mut parts = vec![text(py, &column.name)?];
        let mut kind = &column.kind;
        for &index in path.iter().rev() {
            if kind.id() != Id::Struct {
                return Ok(None);
            }
            let (name, field) = some!(kind.struct_children().unwrap_or_default().get(index));
            if name.is_empty() {
                return Ok(None);
            }
            parts.push(text(py, name)?);
            kind = field;
        }
        if *kind != expression.return_type {
            return Ok(None);
        }
        let node = some!(self.node("Col", (PyTuple::new(py, parts)?,))?);
        Ok(Some((node, kind.clone())))
    }

    fn constant(&self, expression: &Expression, kind: &LogicalType) -> Node<'py> {
        let ExpressionKind::Constant(constant) = &expression.kind else {
            return Ok(None);
        };
        let value = &constant.value;
        // A type with an alias, such as JSON, may compare differently from its storage type.
        if value.is_null()
            || value.logical_type() != kind
            || kind.alias().is_some()
            || kind.extension_info().is_some()
        {
            return Ok(None);
        }
        let py = self.nodes.py();
        let literal = some!(python_value(py, value).unwrap_or(None));
        self.node("Lit", (literal, kind.to_string()))
    }
}

/// The field a call reads, if it is the engine's own access to a field: another function may have
/// the name, but only the engine's has this bind data.
fn struct_field(function: &BoundFunctionExpression) -> Option<usize> {
    if !matches!(&*function.function.name, b"struct_extract" | b"struct_extract_at")
        || function.children.first()?.return_type.id() != Id::Struct
    {
        return None;
    }
    let data = function.bind_info.as_ref()?;
    Some(data.as_any().downcast_ref::<StructExtractBindData>()?.0)
}

fn comparison_operator(operator: ExpressionType) -> Option<&'static str> {
    Some(match operator {
        ExpressionType::CompareEqual => "=",
        ExpressionType::CompareNotequal => "!=",
        ExpressionType::CompareLessthan => "<",
        ExpressionType::CompareLessthanorequalto => "<=",
        ExpressionType::CompareGreaterthan => ">",
        ExpressionType::CompareGreaterthanorequalto => ">=",
        _ => return None,
    })
}

fn flipped(operator: ExpressionType) -> ExpressionType {
    match operator {
        ExpressionType::CompareLessthan => ExpressionType::CompareGreaterthan,
        ExpressionType::CompareLessthanorequalto => ExpressionType::CompareGreaterthanorequalto,
        ExpressionType::CompareGreaterthan => ExpressionType::CompareLessthan,
        ExpressionType::CompareGreaterthanorequalto => ExpressionType::CompareLessthanorequalto,
        other => other,
    }
}

/// The value of a type that Python holds exactly and that a source compares as the engine does.
fn python_value<'py>(py: Python<'py>, value: &Value) -> Node<'py> {
    let representable = match value.logical_type().id() {
        Id::Boolean
        | Id::TinyInt
        | Id::SmallInt
        | Id::Integer
        | Id::BigInt
        | Id::UTinyInt
        | Id::USmallInt
        | Id::UInteger
        | Id::UBigInt
        | Id::HugeInt
        | Id::UHugeInt
        | Id::Decimal
        | Id::Varchar
        | Id::Blob
        | Id::Time => true,
        Id::Float | Id::Double => value.as_f64().is_some_and(f64::is_finite),
        Id::Date => value.as_date().is_some_and(is_python_date),
        Id::Timestamp | Id::TimestampSec | Id::TimestampMs | Id::TimestampTz => {
            let Some(timestamp) = microseconds(value) else {
                return Ok(None);
            };
            if value.logical_type().id() == Id::TimestampTz {
                return Ok(Some(timestamp.0.into_pyobject(py)?.into_any()));
            }
            true
        }
        _ => false,
    };
    if !representable {
        return Ok(None);
    }
    let object = Reader::new(py, "UTC").value(value)?;
    // A time Python cannot hold, such as 24:00, is read as text.
    if value.logical_type().id() == Id::Time && object.is_instance_of::<PyString>() {
        return Ok(None);
    }
    Ok(Some(object))
}

fn is_python_date(date: Date) -> bool {
    date.is_finite() && (1..=9999).contains(&date.to_ymd().0)
}

/// A timestamp in microseconds, if Python has its year.
fn microseconds(value: &Value) -> Option<Timestamp> {
    let stored = value.as_i64()?;
    if !Timestamp::is_finite_raw(stored) {
        return None;
    }
    let timestamp = match value.logical_type().id() {
        Id::TimestampSec => Timestamp::try_from_epoch_seconds(stored).ok()?,
        Id::TimestampMs => Timestamp::try_from_epoch_ms(stored).ok()?,
        _ => Timestamp(stored),
    };
    is_python_date(timestamp.to_date()).then_some(timestamp)
}
