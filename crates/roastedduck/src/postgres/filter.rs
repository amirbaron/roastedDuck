//! The filters of a scan as conditions for the server (`postgres_filter_pushdown.cpp` and
//! the `FilterPushdown` of the database connector). A filter that is written here is not
//! applied again, so the server has to keep exactly the rows that DuckDB would keep.
use roastedduck_ast::ExpressionType;
use roastedduck_planner::{Expression, ExpressionKind};
use roastedduck_postgres::types::{Annotation, PostgresType};
use roastedduck_storage::table_filter::TableFilter;
use roastedduck_types::{LogicalType, LogicalTypeId as L, Value, compare::CompareOp};
use std::fmt::Write;

use super::scan::ScanColumn;
use super::{identifier, literal};

/// What the server's values need to be compared as DuckDB's.
#[derive(Clone, Copy, Debug)]
pub(super) struct Rules {
    pub redshift: bool,
    /// Whether a NUMERIC that is not a number is read as NULL.
    pub nan_as_null: bool,
}

/// The condition for `filter` on `column`, which is `None` for the row id. The result is
/// `None` if the server cannot apply the filter.
pub(super) fn condition(column: Option<&ScanColumn>, filter: &TableFilter, rules: Rules) -> Option<String> {
    let subject = match column {
        Some(column) => Subject {
            sql: identifier(&column.name),
            ty: &column.logical_type,
            postgres: Some(&column.postgres),
            is_text: column.is_text,
            is_row_id: false,
            rules,
        },
        None => Subject {
            sql: "ctid".into(),
            ty: &LogicalType::BIGINT,
            postgres: None,
            is_text: false,
            is_row_id: true,
            rules,
        },
    };
    subject.filter(filter)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Comparison {
    Is(CompareOp),
    DistinctFrom,
    NotDistinctFrom,
}

impl Comparison {
    fn of(ty: ExpressionType) -> Option<Self> {
        Some(match ty {
            ExpressionType::CompareEqual => Self::Is(CompareOp::Equal),
            ExpressionType::CompareNotequal => Self::Is(CompareOp::NotEqual),
            ExpressionType::CompareLessthan => Self::Is(CompareOp::LessThan),
            ExpressionType::CompareLessthanorequalto => Self::Is(CompareOp::LessThanOrEqual),
            ExpressionType::CompareGreaterthan => Self::Is(CompareOp::GreaterThan),
            ExpressionType::CompareGreaterthanorequalto => Self::Is(CompareOp::GreaterThanOrEqual),
            ExpressionType::CompareDistinctFrom => Self::DistinctFrom,
            ExpressionType::CompareNotDistinctFrom => Self::NotDistinctFrom,
            _ => return None,
        })
    }

    /// The comparison with its sides exchanged.
    fn flipped(self) -> Self {
        Self::Is(match self {
            Self::Is(CompareOp::LessThan) => CompareOp::GreaterThan,
            Self::Is(CompareOp::LessThanOrEqual) => CompareOp::GreaterThanOrEqual,
            Self::Is(CompareOp::GreaterThan) => CompareOp::LessThan,
            Self::Is(CompareOp::GreaterThanOrEqual) => CompareOp::LessThanOrEqual,
            _ => return self,
        })
    }

    fn sql(self) -> &'static str {
        match self {
            Self::Is(CompareOp::Equal) => "=",
            Self::Is(CompareOp::NotEqual) => "!=",
            Self::Is(CompareOp::LessThan) => "<",
            Self::Is(CompareOp::LessThanOrEqual) => "<=",
            Self::Is(CompareOp::GreaterThan) => ">",
            Self::Is(CompareOp::GreaterThanOrEqual) => ">=",
            Self::DistinctFrom => "IS DISTINCT FROM",
            Self::NotDistinctFrom => "IS NOT DISTINCT FROM",
        }
    }

    /// Whether the value that is above all others passes.
    fn accepts_greatest(self) -> bool {
        matches!(
            self,
            Self::Is(CompareOp::NotEqual | CompareOp::GreaterThan | CompareOp::GreaterThanOrEqual)
        )
    }
}

/// What a filter is about: a column or a field of it.
#[derive(Clone, Debug)]
struct Subject<'a> {
    sql: String,
    ty: &'a LogicalType,
    postgres: Option<&'a PostgresType>,
    /// Whether the server compares it as the string that DuckDB reads.
    is_text: bool,
    is_row_id: bool,
    rules: Rules,
}

impl Subject<'_> {
    fn field(&self, index: usize) -> Option<Self> {
        let (name, ty) = self.ty.struct_children()?.get(index)?;
        if name.is_empty() {
            return None;
        }
        Some(Self {
            sql: format!("({}).{}", self.sql, identifier(name.to_str().ok()?)),
            ty,
            postgres: self.postgres.and_then(|postgres| postgres.children.get(index)),
            // Which of the types with strings it is is not known.
            is_text: false,
            ..*self
        })
    }

    fn filter(&self, filter: &TableFilter) -> Option<String> {
        match filter {
            TableFilter::IsNull => self.is_null(),
            TableFilter::IsNotNull => self.is_not_null(),
            TableFilter::ConstantComparison { op, constant } => self.compare(Comparison::Is(*op), constant),
            TableFilter::In(values) => self.is_in(values.iter()),
            TableFilter::And(children) => join(
                children
                    .iter()
                    .map(|child| (self.filter(child), is_optional(child))),
                "AND",
            ),
            TableFilter::Or(children) => join(children.iter().map(|child| (self.filter(child), false)), "OR"),
            TableFilter::StructExtract {
                child_index,
                child_filter,
                ..
            } => self.field(*child_index)?.filter(child_filter),
            TableFilter::Optional(child) => self.filter(child.as_deref()?),
            TableFilter::SelectivityOptional(optional) => self.filter(&optional.child),
            TableFilter::Dynamic(_) => None,
            TableFilter::Expression(filter) => {
                let predicate = filter.bound_predicate()?;
                self.expression(predicate.downcast_ref::<Expression>()?)
            }
        }
    }

    fn expression(&self, expression: &Expression) -> Option<String> {
        match &expression.kind {
            ExpressionKind::Comparison(sides) => {
                let comparison = Comparison::of(expression.expression_type)?;
                if let ExpressionKind::Constant(constant) = &sides.right.kind {
                    self.within(&sides.left)?.compare(comparison, &constant.value)
                } else if let ExpressionKind::Constant(constant) = &sides.left.kind {
                    self.within(&sides.right)?
                        .compare(comparison.flipped(), &constant.value)
                } else {
                    None
                }
            }
            ExpressionKind::Conjunction(conjunction) => {
                let operator = match expression.expression_type {
                    ExpressionType::ConjunctionAnd => "AND",
                    ExpressionType::ConjunctionOr => "OR",
                    _ => return None,
                };
                let children = conjunction.children.iter();
                join(children.map(|child| (self.expression(child), false)), operator)
            }
            ExpressionKind::Operator(operator) => {
                let (first, rest) = operator.children.split_first()?;
                let subject = self.within(first)?;
                match expression.expression_type {
                    ExpressionType::OperatorIsNull => subject.is_null(),
                    ExpressionType::OperatorIsNotNull => subject.is_not_null(),
                    ExpressionType::CompareIn => {
                        let values = rest
                            .iter()
                            .map(|value| match &value.kind {
                                ExpressionKind::Constant(constant) => Some(&constant.value),
                                _ => None,
                            })
                            .collect::<Option<Vec<_>>>()?;
                        subject.is_in(values.into_iter())
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The column itself or the field of it that `expression` extracts.
    fn within(&self, expression: &Expression) -> Option<Self> {
        match &expression.kind {
            ExpressionKind::Reference(_) | ExpressionKind::ColumnRef(_) => Some(self.clone()),
            ExpressionKind::Function(function)
                if matches!(&*function.function.name, b"struct_extract" | b"struct_extract_at") =>
            {
                let index = function
                    .bind_info
                    .as_ref()?
                    .as_any()
                    .downcast_ref::<roastedduck_function::StructExtractBindData>()?;
                self.within(function.children.first()?)?.field(index.0)
            }
            _ => None,
        }
    }

    /// Whether the server can have a value for which DuckDB reads NULL. A DOUBLE can be NaN.
    fn can_be_nan(&self) -> bool {
        self.rules.nan_as_null && !self.rules.redshift && self.ty.id() == L::Decimal
    }

    /// Whether this is a NUMERIC that is read as a DOUBLE.
    fn is_double(&self) -> bool {
        self.postgres
            .is_some_and(|postgres| postgres.annotation == Annotation::NumericAsDouble)
    }

    fn is_null(&self) -> Option<String> {
        let sql = &self.sql;
        match self.ty.id() {
            // DuckDB reads NULL as the id of every row.
            _ if self.is_row_id => None,
            // A composite value of NULLs `IS NULL` for the server only.
            L::Struct => Some(format!("{sql} IS NOT DISTINCT FROM NULL")),
            _ if self.can_be_nan() => Some(format!("({sql} IS NULL OR {sql} = 'NaN')")),
            _ => Some(format!("{sql} IS NULL")),
        }
    }

    fn is_not_null(&self) -> Option<String> {
        let sql = &self.sql;
        match self.ty.id() {
            _ if self.is_row_id => None,
            L::Struct => Some(format!("{sql} IS DISTINCT FROM NULL")),
            _ if self.can_be_nan() => Some(format!("{sql} != 'NaN'")),
            _ => Some(format!("{sql} IS NOT NULL")),
        }
    }

    /// The value in the form in which it is compared.
    fn operand(&self) -> String {
        let cast = if self.is_double() {
            // DuckDB compares what is left of the value in a DOUBLE.
            "::DOUBLE PRECISION"
        } else if self.ty.id() == L::Varchar && !self.is_text {
            "::VARCHAR"
        } else {
            ""
        };
        format!("{}{cast}", self.sql)
    }

    fn compare(&self, comparison: Comparison, constant: &Value) -> Option<String> {
        if self.is_row_id {
            return Some("FALSE".into());
        }
        let constant = self.constant(constant)?;
        let collation = if self.ty.id() == L::Varchar {
            " COLLATE \"C\""
        } else {
            ""
        };
        let condition = format!("{} {} {constant}{collation}", self.operand(), comparison.sql());
        if self.can_be_nan() && comparison.accepts_greatest() {
            return Some(format!("({condition} AND {} != 'NaN')", self.sql));
        }
        Some(condition)
    }

    fn is_in<'v>(&self, values: impl Iterator<Item = &'v Value>) -> Option<String> {
        if self.is_row_id {
            return Some("FALSE".into());
        }
        let values = values
            .map(|value| self.constant(value))
            .collect::<Option<Vec<_>>>()?;
        if values.is_empty() {
            return Some("FALSE".into());
        }
        Some(format!("{} IN ({})", self.operand(), values.join(", ")))
    }

    /// A constant that is compared with this subject.
    fn constant(&self, value: &Value) -> Option<String> {
        if value.is_null() || value.logical_type().id() != self.ty.id() {
            return None;
        }
        match self.ty.id() {
            L::Boolean | L::SmallInt | L::Integer | L::BigInt | L::UInteger | L::Decimal => {
                value.to_varchar().ok()
            }
            L::Float => Some(format!("'{}'::REAL", value.to_varchar().ok()?)),
            L::Double => {
                let text = value.to_varchar().ok()?;
                let number = value.as_f64()?;
                Some(if number.is_finite() {
                    text
                } else {
                    format!("'{text}'::DOUBLE PRECISION")
                })
            }
            L::Varchar => {
                let text = value.as_str()?;
                // The server's CHAR(n) ignores trailing spaces, also those of the constant.
                let padded = self.is_text
                    && text.ends_with(' ')
                    && self
                        .postgres
                        .is_some_and(|postgres| postgres.annotation == Annotation::FixedLengthChar);
                (!padded && !text.contains('\0')).then(|| literal(text))
            }
            L::Blob => Some(blob(value.as_bytes()?, self.rules.redshift)),
            L::Date | L::Time | L::TimeTz | L::Timestamp | L::TimestampTz | L::Interval | L::Uuid => {
                let text = value.to_varchar().ok()?;
                // The server writes the era elsewhere.
                (!text.contains("(BC)")).then(|| literal(&text))
            }
            _ => None,
        }
    }
}

/// `parts` holds for each child its condition and whether a conjunction can go without.
fn join(parts: impl Iterator<Item = (Option<String>, bool)>, operator: &str) -> Option<String> {
    let mut conditions = Vec::new();
    for (condition, optional) in parts {
        match condition {
            Some(condition) => conditions.push(condition),
            None if optional => {}
            None => return None,
        }
    }
    (!conditions.is_empty()).then(|| format!("({})", conditions.join(&format!(" {operator} "))))
}

/// Redshift reads `'\x41'::BYTEA` as the bytes `x41`.
fn blob(bytes: &[u8], redshift: bool) -> String {
    let (start, end) = if redshift {
        ("FROM_HEX('", "')")
    } else {
        ("'\\x", "'::BYTEA")
    };
    let mut sql = String::with_capacity(start.len() + 2 * bytes.len() + end.len());
    sql += start;
    for byte in bytes {
        let _ = write!(sql, "{byte:02X}");
    }
    sql + end
}

/// Whether the rows that a filter removes are removed again later, if they matter at all.
pub(super) fn is_optional(filter: &TableFilter) -> bool {
    match filter {
        TableFilter::Optional(_) | TableFilter::SelectivityOptional(_) | TableFilter::Dynamic(_) => true,
        TableFilter::And(children) => children.iter().all(is_optional),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roastedduck_function::cast::ValueCast;

    fn written(ty: LogicalType, filter: &TableFilter) -> Option<String> {
        let column = ScanColumn {
            name: "col".into(),
            postgres: PostgresType::created(&ty),
            is_text: ty.id() == L::Varchar,
            logical_type: ty,
        };
        let rules = Rules {
            redshift: false,
            nan_as_null: true,
        };
        condition(Some(&column), filter, rules)
    }

    fn compared(op: CompareOp, constant: Value) -> Option<String> {
        written(
            constant.logical_type().clone(),
            &TableFilter::ConstantComparison { op, constant },
        )
    }

    fn is_in(values: Vec<Value>) -> Option<String> {
        written(values[0].logical_type().clone(), &TableFilter::In(values))
    }

    #[test]
    fn lists_of_constants() {
        let blob = |text: &str| Value::blob(text.as_bytes());
        assert_eq!(
            is_in(vec![blob("dpfkg"), blob("other")]).unwrap(),
            r#""col" IN ('\x6470666B67'::BYTEA, '\x6F74686572'::BYTEA)"#
        );
        assert_eq!(is_in(vec![blob("'\\")]).unwrap(), r#""col" IN ('\x275C'::BYTEA)"#);
        assert_eq!(
            is_in(vec![Value::integer(1), Value::integer(2)]).unwrap(),
            r#""col" IN (1, 2)"#
        );
        assert_eq!(
            is_in(vec![Value::varchar("foo"), Value::varchar("it's")]).unwrap(),
            r#""col" IN ('foo', 'it''s')"#
        );
    }

    #[test]
    fn a_conjunction_can_only_go_without_an_optional_filter() {
        let numbers = LogicalType::list(LogicalType::INTEGER);
        let is_one = || TableFilter::ConstantComparison {
            op: CompareOp::Equal,
            constant: Value::list(LogicalType::INTEGER, vec![Value::integer(1)]),
        };
        let and = |first| {
            written(
                numbers.clone(),
                &TableFilter::And(vec![first, TableFilter::IsNull]),
            )
        };
        let or = |first| {
            written(
                numbers.clone(),
                &TableFilter::Or(vec![first, TableFilter::IsNull]),
            )
        };

        assert_eq!(
            and(TableFilter::IsNotNull).unwrap(),
            r#"("col" IS NOT NULL AND "col" IS NULL)"#
        );
        assert_eq!(
            or(TableFilter::IsNotNull).unwrap(),
            r#"("col" IS NOT NULL OR "col" IS NULL)"#
        );
        // A list cannot be written.
        assert_eq!(and(is_one()), None);
        assert_eq!(or(is_one()), None);
        let optional = || TableFilter::Optional(Some(Box::new(is_one())));
        assert_eq!(and(optional()).unwrap(), r#"("col" IS NULL)"#);
        assert_eq!(or(optional()), None);
    }

    #[test]
    fn a_time_with_a_time_zone_has_the_offset() {
        let compared = |text: &str| {
            let constant = Value::varchar(text).try_cast(&LogicalType::TIMESTAMP_TZ).unwrap();
            compared(CompareOp::LessThan, constant).unwrap()
        };
        assert_eq!(
            compared("2024-01-01 11:30:00.5+00"),
            r#""col" < '2024-01-01 11:30:00.5+00'"#
        );
        assert_eq!(compared("infinity"), r#""col" < 'infinity'"#);
        assert_eq!(compared("-infinity"), r#""col" < '-infinity'"#);
        // The server has another way to write this year.
        let old = Value::varchar("0044-03-15 (BC)")
            .try_cast(&LogicalType::DATE)
            .unwrap();
        assert_eq!(super::tests::compared(CompareOp::Equal, old), None);
    }

    #[test]
    fn a_decimal_that_is_no_number_is_null() {
        let one = Value::varchar("1.5")
            .try_cast(&LogicalType::decimal(4, 1))
            .unwrap();
        assert_eq!(
            compared(CompareOp::GreaterThan, one.clone()).unwrap(),
            r#"("col" > 1.5 AND "col" != 'NaN')"#
        );
        assert_eq!(compared(CompareOp::LessThan, one).unwrap(), r#""col" < 1.5"#);
        let decimal = LogicalType::decimal(4, 1);
        assert_eq!(
            written(decimal.clone(), &TableFilter::IsNull).unwrap(),
            r#"("col" IS NULL OR "col" = 'NaN')"#
        );
        assert_eq!(
            written(decimal, &TableFilter::IsNotNull).unwrap(),
            r#""col" != 'NaN'"#
        );
        // A double can be.
        let column = ScanColumn {
            name: "col".into(),
            logical_type: LogicalType::DOUBLE,
            postgres: PostgresType::annotated(Annotation::NumericAsDouble),
            is_text: false,
        };
        let rules = Rules {
            redshift: false,
            nan_as_null: true,
        };
        assert_eq!(
            condition(Some(&column), &TableFilter::IsNull, rules).unwrap(),
            r#""col" IS NULL"#
        );
    }
}
