//! Columns whose values are others here than at the server: `jsonb` or `inet` are strings here,
//! a `numeric` without a scale is a `DOUBLE`, and one with a scale that is not a number is NULL.
use roastedduck_postgres::types::{Annotation, PostgresType};
use roastedduck_types::{LogicalType, LogicalTypeId};

use super::types::cast_sql;
use crate::postgres::catalog::table::PgColumn;

/// What makes the server's values of a column those that DuckDB reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Reading {
    cast: Option<String>,
    /// It can have a `NaN` that is read as NULL.
    pub can_be_nan: bool,
    /// The server cannot make them. The column can still be read.
    pub is_opaque: bool,
}

impl Reading {
    pub const PLAIN: Self = Self {
        cast: None,
        can_be_nan: false,
        is_opaque: false,
    };

    fn cast(ty: &str) -> Self {
        Self {
            cast: Some(ty.to_owned()),
            ..Self::PLAIN
        }
    }

    pub fn of_column(column: &PgColumn) -> Self {
        if column.logical_type.id() == LogicalTypeId::Varchar {
            let is_plain = column.is_text() && column.postgres.annotation == Annotation::Standard;
            return if is_plain { Self::PLAIN } else { Self::cast("TEXT") };
        }
        Self::of_type(&column.logical_type, &column.postgres)
    }

    pub fn of_type(ty: &LogicalType, postgres: &PostgresType) -> Self {
        match postgres.annotation {
            Annotation::Standard => {}
            Annotation::NumericAsDouble => return Self::cast("DOUBLE PRECISION"),
            Annotation::CastToVarchar | Annotation::Jsonb | Annotation::FixedLengthChar => {
                return Self::cast("TEXT");
            }
            _ => return Self::OPAQUE,
        }
        match ty.id() {
            LogicalTypeId::Decimal => Self {
                can_be_nan: true,
                ..Self::PLAIN
            },
            LogicalTypeId::List => {
                let (Some(child), Some(child_type)) = (ty.child_type(), postgres.children.first()) else {
                    return Self::OPAQUE;
                };
                let child = Self::of_type(child, child_type);
                Self {
                    cast: child
                        .cast
                        .map(|ty| if ty.ends_with("[]") { ty } else { ty + "[]" }),
                    // A list is not searched for them.
                    can_be_nan: false,
                    is_opaque: child.is_opaque,
                }
            }
            LogicalTypeId::Struct => {
                let fields = ty.struct_children().unwrap_or_default().iter().map(|(_, ty)| ty);
                let is_plain = fields
                    .zip(&postgres.children)
                    .all(|(field, postgres)| Self::of_type(field, postgres) == Self::PLAIN);
                if is_plain { Self::PLAIN } else { Self::OPAQUE }
            }
            _ => Self::PLAIN,
        }
    }

    const OPAQUE: Self = Self {
        is_opaque: true,
        ..Self::PLAIN
    };

    /// The value of the column `sql`. `nan_is_null` if a `NaN` is to be NULL.
    pub fn apply(&self, sql: String, nan_is_null: bool) -> String {
        let value = if nan_is_null && self.can_be_nan {
            format!("NULLIF({sql}, 'NaN')")
        } else {
            sql
        };
        match &self.cast {
            Some(ty) => cast_sql(&value, ty),
            None => value,
        }
    }
}
