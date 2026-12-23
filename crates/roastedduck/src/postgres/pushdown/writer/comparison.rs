//! Comparisons and conditions. DuckDB casts what it compares to a common type; the server does
//! that in other ways, or not at all.
use roastedduck_ast::{ExpressionType, ParsedExpression, ParsedExpressionKind};
use roastedduck_function::cast::ValueCast;
use roastedduck_planner::function_binder::try_bind_comparison;
use roastedduck_postgres::types::Annotation;
use roastedduck_types::{LogicalType, LogicalTypeId as L, Value};

use super::expression::Use;
use super::types::{is_exact, is_float, is_null, is_timestamp};
use super::{Failure, Writer, Written, unsupported};
use crate::postgres::pushdown::constants::{constant_value, interval_literal, supports_value};

/// How values of a type are ordered if they have strings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StringOrder {
    /// They have none.
    None,
    /// The order can be given with a collation.
    Collatable,
    /// The strings are inside of something that has no collation.
    Fixed,
}

impl StringOrder {
    pub fn of(ty: &LogicalType) -> Self {
        match ty.id() {
            L::Varchar => Self::Collatable,
            L::List | L::Array => ty.child_type().map_or(Self::Fixed, Self::of),
            _ if ty.contains_type(|ty| ty.id() == L::Varchar) => Self::Fixed,
            _ => Self::None,
        }
    }
}

pub(super) const fn operator(comparison: ExpressionType) -> Option<&'static str> {
    Some(match comparison {
        ExpressionType::CompareEqual => "=",
        ExpressionType::CompareNotequal => "<>",
        ExpressionType::CompareLessthan => "<",
        ExpressionType::CompareGreaterthan => ">",
        ExpressionType::CompareLessthanorequalto => "<=",
        ExpressionType::CompareGreaterthanorequalto => ">=",
        ExpressionType::CompareDistinctFrom => "IS DISTINCT FROM",
        ExpressionType::CompareNotDistinctFrom => "IS NOT DISTINCT FROM",
        _ => return None,
    })
}

const fn is_ordering(comparison: ExpressionType) -> bool {
    matches!(
        comparison,
        ExpressionType::CompareLessthan
            | ExpressionType::CompareLessthanorequalto
            | ExpressionType::CompareGreaterthan
            | ExpressionType::CompareGreaterthanorequalto
    )
}

/// The digits behind the point of an exact number. A type that holds two others can have fewer
/// than one of them, as there are 38 digits at most.
fn scale(ty: &LogicalType) -> u8 {
    ty.decimal_properties().map_or(0, |(_, scale)| scale)
}

/// Whether the server compares values of type `source` with those of type `target` as if they
/// were cast to it.
fn is_converted(source: &LogicalType, target: &LogicalType) -> bool {
    source == target
        || is_null(source)
        || (is_exact(source) && is_exact(target) && scale(source) <= scale(target))
        || (target.id() == L::Double && (is_exact(source) || is_float(source)))
        || (is_timestamp(source) && is_timestamp(target))
}

/// Where a condition is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Place {
    /// It only matters whether it is true: NULL is as good as false.
    Filter,
    Value,
}

impl<'q> Writer<'q> {
    /// The value of a literal.
    pub(super) fn literal_value(expression: &ParsedExpression) -> Option<Value> {
        interval_literal(expression)
            .map(Value::interval)
            .or_else(|| constant_value(expression))
    }

    /// An expression as a value of type `target`.
    pub(super) fn converted(&mut self, expression: &'q ParsedExpression, target: &LogicalType) -> Written {
        if let Some(value) = Self::literal_value(expression) {
            if value.is_null() || value.logical_type() == target {
                return self.expression(expression);
            }
            let value = value.try_cast_as(&self.context.casts, target, false);
            return match value {
                Ok(value) if supports_value(&value) && !value.is_null() => self.constant(&value),
                _ => unsupported("constant cannot be converted to the compared type"),
            };
        }
        let source = self.known_type(expression)?;
        let sql = self.expression(expression)?;
        self.convert(sql, &source, target)
    }

    pub(super) fn convert(&mut self, sql: String, source: &LogicalType, target: &LogicalType) -> Written {
        if is_converted(source, target) {
            Ok(sql)
        } else {
            self.cast(sql, source, target)
        }
    }

    /// The type in which DuckDB compares these.
    pub(super) fn common_type(&mut self, operands: &[&'q ParsedExpression]) -> Written<LogicalType> {
        let mut target: Option<LogicalType> = None;
        for operand in operands {
            let ty = match Self::literal_value(operand) {
                Some(value) => value.logical_type().clone(),
                None => self.known_type(operand)?,
            };
            target = Some(match target {
                None => ty,
                Some(target) => self.common_type_of(&target, &ty)?,
            });
        }
        target.map_or_else(|| unsupported("nothing to compare"), Ok)
    }

    pub(super) fn common_type_of(&self, left: &LogicalType, right: &LogicalType) -> Written<LogicalType> {
        try_bind_comparison(self.context, left, right, ExpressionType::CompareEqual)?
            .map_or_else(|| unsupported("operands cannot be compared"), Ok)
    }

    /// Writes what is compared with each other. If `raw` is given, the column there is written
    /// without looking for a `NaN`.
    fn operands(
        &mut self,
        operands: &[&'q ParsedExpression],
        is_ordered: bool,
        raw: Option<usize>,
    ) -> Written<Vec<String>> {
        let target = self.common_type(operands)?;
        let mut written = Vec::with_capacity(operands.len());
        for (index, operand) in operands.iter().enumerate() {
            let sql = if raw == Some(index) {
                let source = self.known_type(operand)?;
                let sql = self.raw_column(operand)?;
                self.convert(sql, &source, &target)?
            } else {
                self.converted(operand, &target)?
            };
            written.push(sql);
        }
        if is_ordered {
            // The collation of one counts for all.
            written[0] = self.ordered(std::mem::take(&mut written[0]), &target)?;
        }
        Ok(written)
    }

    /// A column of type CHAR(n) and constants that are tested for equality, if these are such. The
    /// server ignores the spaces behind them, so the column does not have to be cast, and an
    /// index of it can be used.
    fn padded(&mut self, operands: &[&'q ParsedExpression]) -> Written<Option<Vec<String>>> {
        let mut written = Vec::with_capacity(operands.len());
        let mut columns = 0;
        for operand in operands {
            if let ParsedExpressionKind::ColumnRef(column) = &operand.kind {
                match self.find_column(&column.column_names)? {
                    Some(found) if found.column().postgres.annotation == Annotation::FixedLengthChar => {}
                    _ => return Ok(None),
                }
                columns += 1;
                written.push(self.column(column, Use::Padded)?);
                continue;
            }
            match constant_value(operand) {
                Some(value)
                    if value.logical_type().id() == L::Varchar
                        && value.as_bytes().is_some_and(|text| !text.ends_with(b" "))
                        && supports_value(&value) =>
                {
                    written.push(self.constant(&value)?);
                }
                _ => return Ok(None),
            }
        }
        Ok((columns == 1).then_some(written))
    }

    /// The first column among these that can have a `NaN`. An index is only used for a column
    /// that is compared as it is.
    fn numeric_column(&mut self, operands: &[&'q ParsedExpression], place: Place) -> Written<Option<usize>> {
        if place == Place::Value || !self.nan_is_null {
            return Ok(None);
        }
        for (index, operand) in operands.iter().enumerate() {
            if let ParsedExpressionKind::ColumnRef(column) = &operand.kind
                && let Some(found) = self.find_column(&column.column_names)?
                && found.column().reading.can_be_nan
                && found.column().ty.id() == L::Decimal
            {
                return Ok(Some(index));
            }
        }
        Ok(None)
    }

    pub(super) fn comparison(
        &mut self,
        comparison: ExpressionType,
        operands: [&'q ParsedExpression; 2],
        place: Place,
    ) -> Written {
        use ExpressionType as E;
        let Some(operator) = operator(comparison) else {
            return unsupported("a comparison");
        };
        if matches!(comparison, E::CompareEqual | E::CompareNotequal)
            && let Some(written) = self.padded(&operands)?
        {
            return Ok(format!("({} {operator} {})", written[0], written[1]));
        }
        let raw = match comparison {
            E::CompareDistinctFrom | E::CompareNotDistinctFrom => None,
            _ => self.numeric_column(&operands, place)?,
        };
        let written = self.operands(&operands, is_ordering(comparison), raw)?;
        let sql = format!("({} {operator} {})", written[0], written[1]);
        // A `NaN` is above all other numbers.
        let accepts_nan = match (comparison, raw) {
            (_, None) | (E::CompareEqual, _) => false,
            (E::CompareNotequal, _) => true,
            (E::CompareGreaterthan | E::CompareGreaterthanorequalto, Some(index)) => index == 0,
            (_, Some(index)) => index == 1,
        };
        match raw {
            Some(index) if accepts_nan => Ok(format!("({sql} AND {} <> 'NaN')", written[index])),
            _ => Ok(sql),
        }
    }

    pub(super) fn between(&mut self, operands: [&'q ParsedExpression; 3], place: Place) -> Written {
        let raw = self.numeric_column(&operands[..1], place)?;
        let written = self.operands(&operands, true, raw)?;
        Ok(format!(
            "({} BETWEEN {} AND {})",
            written[0], written[1], written[2]
        ))
    }

    pub(super) fn is_in(&mut self, operands: &'q [ParsedExpression], negated: bool, place: Place) -> Written {
        let operands: Vec<_> = operands.iter().collect();
        let raw = if negated {
            None
        } else {
            self.numeric_column(&operands[..1], place)?
        };
        let written = match self.padded(&operands)? {
            Some(written) => written,
            None => self.operands(&operands, false, raw)?,
        };
        let operator = if negated { "NOT IN" } else { "IN" };
        Ok(format!(
            "({} {operator} ({}))",
            written[0],
            written[1..].join(", ")
        ))
    }

    /// `sql` with the order that it has here.
    pub(super) fn ordered(&self, sql: String, ty: &LogicalType) -> Written {
        if self.binary_collation {
            return Ok(sql);
        }
        match StringOrder::of(ty) {
            StringOrder::None => Ok(sql),
            StringOrder::Collatable => {
                // Only a string has a collation, and what is one here may be none there.
                let list = if ty.id() == L::Varchar { "" } else { "[]" };
                Ok(format!("CAST({sql} AS TEXT{list}) COLLATE \"C\""))
            }
            StringOrder::Fixed => unsupported("the string ordering of the database differs from DuckDB's"),
        }
    }

    pub(super) fn ordered_expression(&mut self, expression: &'q ParsedExpression) -> Written {
        let sql = self.expression(expression)?;
        if self.binary_collation {
            return Ok(sql);
        }
        let ty = self.known_type(expression)?;
        self.ordered(sql, &ty)
    }

    /// A condition. Here, numbers and strings can be conditions, too.
    pub(super) fn condition(&mut self, expression: &'q ParsedExpression, place: Place) -> Written {
        match &expression.kind {
            ParsedExpressionKind::Conjunction(conjunction) => {
                let mut parts = Vec::with_capacity(conjunction.children.len());
                for child in &conjunction.children {
                    parts.push(self.condition(child, place)?);
                }
                let operator = match expression.expression_type {
                    ExpressionType::ConjunctionAnd => " AND ",
                    _ => " OR ",
                };
                Ok(format!("({})", parts.join(operator)))
            }
            ParsedExpressionKind::Comparison(comparison) => self.comparison(
                expression.expression_type,
                [&comparison.left, &comparison.right],
                place,
            ),
            ParsedExpressionKind::Between(between) => {
                self.between([&between.input, &between.lower, &between.upper], place)
            }
            ParsedExpressionKind::Operator(operator)
                if matches!(
                    expression.expression_type,
                    ExpressionType::CompareIn | ExpressionType::CompareNotIn
                ) =>
            {
                let negated = expression.expression_type == ExpressionType::CompareNotIn;
                self.is_in(&operator.children, negated, place)
            }
            _ => self.converted(expression, &LogicalType::BOOLEAN),
        }
    }

    pub(super) fn filter(&mut self, expression: &'q ParsedExpression) -> Result<String, Failure> {
        self.condition(expression, Place::Filter)
    }
}
