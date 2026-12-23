//! The order of the rows of two vectors of the same type, nested ones included, without
//! making a [`Value`](crate::Value) of any of them. It is that of
//! [`Value::compare_not_distinct`](crate::Value::compare_not_distinct).

use std::cmp::Ordering;

use roastedduck_common::{Error, Result};

use crate::compare::SqlOrd;
use crate::{Interval, ListEntry, LogicalTypeId, PhysicalType, Sel, StringT, Vector, VectorKind};

/// Compares a row of the left vector with one of the right vector.
pub(crate) type RowOrder<'a> = Box<dyn Fn(usize, usize) -> Ordering + 'a>;

/// NULLs sort after every other value and are equal to each other.
fn nulls_last<T>(left: Option<T>, right: Option<T>, order: impl FnOnce(T, T) -> Ordering) -> Ordering {
    match (left, right) {
        (Some(left), Some(right)) => order(left, right),
        (left, right) => left.is_none().cmp(&right.is_none()),
    }
}

/// The order of the rows of `left` and `right`, whose types must be stored alike.
pub(crate) fn row_order<'a>(left: &'a Vector, right: &'a Vector) -> Result<RowOrder<'a>> {
    let physical = left.logical_type().physical_type();
    if physical != right.logical_type().physical_type() {
        return Err(different_storage());
    }
    // Values know what these hold, and a sequence has no slots to look at.
    let by_value = |vector: &Vector| {
        vector.kind() == VectorKind::Sequence
            || matches!(
                vector.logical_type().id(),
                LogicalTypeId::Type | LogicalTypeId::Union | LogicalTypeId::Variant
            )
    };
    if by_value(left) || by_value(right) {
        return Ok(Box::new(move |l, r| {
            let order = left.get_value(l).compare_not_distinct(&right.get_value(r));
            order.unwrap_or(Ordering::Equal)
        }));
    }
    Ok(match physical {
        PhysicalType::Bool => fixed::<bool>(left, right),
        PhysicalType::Int8 => fixed::<i8>(left, right),
        PhysicalType::Int16 => fixed::<i16>(left, right),
        PhysicalType::Int32 => fixed::<i32>(left, right),
        PhysicalType::Int64 => fixed::<i64>(left, right),
        PhysicalType::Int128 => fixed::<i128>(left, right),
        PhysicalType::UInt8 => fixed::<u8>(left, right),
        PhysicalType::UInt16 => fixed::<u16>(left, right),
        PhysicalType::UInt32 => fixed::<u32>(left, right),
        PhysicalType::UInt64 => fixed::<u64>(left, right),
        PhysicalType::UInt128 => fixed::<u128>(left, right),
        PhysicalType::Float => fixed::<f32>(left, right),
        PhysicalType::Double => fixed::<f64>(left, right),
        PhysicalType::Interval => fixed::<Interval>(left, right),
        PhysicalType::Varchar => {
            let (ls, rs) = (left.unified::<StringT>(), right.unified::<StringT>());
            Box::new(move |l, r| {
                nulls_last(ls.get(l), rs.get(r), |l, r| {
                    l.quick_cmp(&r)
                        .unwrap_or_else(|| left.string_value(&l).cmp(right.string_value(&r)))
                })
            })
        }
        PhysicalType::Struct => {
            let (Some(ls), Some(rs)) = (left.struct_children(), right.struct_children()) else {
                return Err(different_storage());
            };
            if ls.len() != rs.len() {
                return Err(different_storage());
            }
            let fields = (ls.iter().zip(rs))
                .map(|(left, right)| row_order(left, right))
                .collect::<Result<Vec<_>>>()?;
            let slots = (Slots::new(left), Slots::new(right));
            Box::new(move |l, r| {
                nulls_last(slots.0.get(l), slots.1.get(r), |l, r| {
                    let mut orders = fields.iter().map(|field| field(l, r));
                    orders.find(|order| order.is_ne()).unwrap_or(Ordering::Equal)
                })
            })
        }
        PhysicalType::List => {
            let (Some((ls, _)), Some((rs, _))) = (left.list_child(), right.list_child()) else {
                return Err(different_storage());
            };
            let element = row_order(ls, rs)?;
            let (ls, rs) = (left.unified::<ListEntry>(), right.unified::<ListEntry>());
            Box::new(move |l, r| {
                nulls_last(ls.get(l), rs.get(r), |l, r| {
                    sequences(
                        &element,
                        (l.offset as usize, l.length as usize),
                        (r.offset as usize, r.length as usize),
                    )
                })
            })
        }
        PhysicalType::Array => {
            let size = |vector: &Vector| vector.logical_type().array_child().map(|(_, size)| size as usize);
            let (Some(ls), Some(rs)) = (left.array_child(), right.array_child()) else {
                return Err(different_storage());
            };
            let (Some(left_size), Some(right_size)) = (size(left), size(right)) else {
                return Err(different_storage());
            };
            let element = row_order(ls, rs)?;
            let slots = (Slots::new(left), Slots::new(right));
            Box::new(move |l, r| {
                nulls_last(slots.0.get(l), slots.1.get(r), |l, r| {
                    sequences(&element, (l * left_size, left_size), (r * right_size, right_size))
                })
            })
        }
        PhysicalType::Unknown | PhysicalType::Bit | PhysicalType::Invalid => return Err(different_storage()),
    })
}

fn different_storage() -> Error {
    Error::internal("comparison of differently stored nested values")
}

fn fixed<'a, T: SqlOrd>(left: &'a Vector, right: &'a Vector) -> RowOrder<'a> {
    let (left, right) = (left.unified::<T>(), right.unified::<T>());
    Box::new(move |l, r| {
        nulls_last(left.get(l), right.get(r), |l, r| {
            if l.sql_eq(r) {
                Ordering::Equal
            } else if l.sql_gt(r) {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        })
    })
}

/// Compares elements given by the first one and their number. A prefix sorts first.
fn sequences(element: &RowOrder<'_>, left: (usize, usize), right: (usize, usize)) -> Ordering {
    let mut orders = (0..left.1.min(right.1)).map(|index| element(left.0 + index, right.0 + index));
    (orders.find(|order| order.is_ne())).unwrap_or_else(|| left.1.cmp(&right.1))
}

/// Where the fields or elements of a row are.
struct Slots<'a> {
    vector: &'a Vector,
    sel: Sel<'a>,
}

impl<'a> Slots<'a> {
    fn new(vector: &'a Vector) -> Self {
        let sel = vector.sel();
        Self { vector, sel }
    }

    /// The slot of a row that is not NULL.
    fn get(&self, row: usize) -> Option<usize> {
        (!self.vector.is_null(row)).then(|| self.sel.slot(row))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LogicalType, SelectionVector, Value};

    fn vector(ty: &LogicalType, values: &[Value]) -> Vector {
        let mut vector = Vector::flat(ty.clone(), values.len());
        for (row, value) in values.iter().enumerate() {
            vector.set_value(row, value).unwrap();
        }
        vector
    }

    /// Every pair of rows compares like the values, also through selections.
    fn check(ty: &LogicalType, mut values: Vec<Value>) {
        values.push(Value::null(ty.clone()));
        let flat = vector(ty, &values);
        let reversed = (0..values.len() as u32).rev().collect::<Vec<_>>();
        let selected = flat.slice(&SelectionVector::new(reversed));
        let order = row_order(&flat, &selected).unwrap();
        for (l, left) in values.iter().enumerate() {
            for (r, right) in values.iter().rev().enumerate() {
                assert_eq!(
                    Some(order(l, r)),
                    left.compare_not_distinct(right),
                    "{left:?} and {right:?}"
                );
            }
        }
    }

    #[test]
    fn rows_are_ordered_like_values() {
        let doubles = [f64::NAN, -0.0, 0.0, 1.5, -3.0].map(Value::double);
        check(&LogicalType::DOUBLE, doubles.to_vec());
        let texts = [
            "",
            "a",
            "a longer string than twelve",
            "a longer string than that",
        ]
        .map(Value::varchar);
        check(&LogicalType::VARCHAR, texts.to_vec());

        let pair = LogicalType::struct_type(vec![
            ("a".into(), LogicalType::VARCHAR),
            ("b".into(), LogicalType::DOUBLE),
        ]);
        let mut pairs = Vec::new();
        for text in texts.iter().chain([&Value::null(LogicalType::VARCHAR)]) {
            for double in doubles.iter().chain([&Value::null(LogicalType::DOUBLE)]) {
                pairs.push(Value::struct_value(vec![
                    ("a".into(), text.clone()),
                    ("b".into(), double.clone()),
                ]));
            }
        }
        check(&pair, pairs.clone());

        let mut lists = vec![Value::list(pair.clone(), Vec::new())];
        for start in 0..pairs.len() - 3 {
            for length in 1..3 {
                lists.push(Value::list(pair.clone(), pairs[start..start + length].to_vec()));
            }
        }
        check(&LogicalType::list(pair), lists);
    }
}
