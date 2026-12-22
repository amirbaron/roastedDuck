//! `array_distance`, `array_inner_product`, `array_negative_inner_product`,
//! `array_cosine_similarity`, `array_cosine_distance`, `array_cross_product` (DuckDB's
//! `array_functions.cpp`) and the `list_*` equivalents (`list_distance.cpp`).

use std::borrow::Cow;
use std::ops::Range;

use roastedduck_common::{Error, Result};
use roastedduck_function::{BindInput, FunctionData, ScalarFunction, ScalarFunctionSet};
use roastedduck_types::identifier::sql_identifier_bytes;
use roastedduck_types::{DataChunk, ListEntry, LogicalType, LogicalTypeId, Unified, Vector, VectorKind};

use super::kernels::{Float, Fold, cross_product};
use crate::scalar::executor::addressable;
use crate::scalar::nested::ListInput;

type BindResult = Result<Option<std::sync::Arc<dyn FunctionData>>>;

fn null_argument(name: &str, side: &str) -> Error {
    Error::invalid_input(roastedduck_common::byte_format!(
        "{}: {side} argument can not contain NULL values",
        sql_identifier_bytes(name.as_bytes())
    ))
}

/// `vector` with its elements in the slots of a flat child vector.
fn contiguous(vector: &Vector, count: usize) -> Cow<'_, Vector> {
    if vector
        .array_child()
        .is_some_and(|child| child.kind() == VectorKind::Flat)
    {
        return Cow::Borrowed(vector);
    }
    let mut flat = vector.flattened(count);
    let size = flat
        .logical_type()
        .array_child()
        .map_or(0, |(_, size)| size as usize);
    if let Some(child) = flat.array_child_mut() {
        child.flatten(count * size);
    }
    Cow::Owned(flat)
}

/// An ARRAY argument, prepared for row access.
struct ArrayInput<'a, T> {
    array: &'a Vector,
    elements: Unified<'a, T>,
    size: usize,
    side: &'static str,
}

impl<'a, T: Float> ArrayInput<'a, T> {
    /// `array` must be [`contiguous`].
    fn new(array: &'a Vector, side: &'static str) -> Result<Self> {
        let (Some((_, size)), Some(child)) = (array.logical_type().array_child(), array.array_child()) else {
            return Err(Error::internal("array function on a non-array vector"));
        };
        Ok(Self {
            array,
            elements: child.unified::<T>(),
            size: size as usize,
            side,
        })
    }

    #[inline]
    fn is_null(&self, row: usize) -> bool {
        self.array.is_null(row)
    }

    /// The elements of row `row`, for the function `name`.
    #[inline]
    fn elements(&self, row: usize, name: &str) -> Result<&'a [T]> {
        let start = self.array.sel().slot(row) * self.size;
        let range = start..start + self.size;
        let validity = self.elements.validity;
        if !validity.is_all_valid() && range.clone().any(|index| !validity.is_valid(index)) {
            return Err(null_argument(name, self.side));
        }
        Ok(&self.elements.values[range])
    }
}

/// DuckDB's `ArrayGenericFold`.
fn array_fold<T: Float>(args: &DataChunk, result: &mut Vector, name: &str, fold: Fold) -> Result<()> {
    let count = args.len();
    let (left, right) = (
        contiguous(args.column(0), count),
        contiguous(args.column(1), count),
    );
    let left = ArrayInput::<T>::new(&left, "left")?;
    let right = ArrayInput::<T>::new(&right, "right")?;
    result.reset_flat(count);
    let mut nulls = Vec::new();
    for (row, output) in result.values_mut::<T>().iter_mut().take(count).enumerate() {
        if left.is_null(row) || right.is_null(row) {
            nulls.push(row);
        } else {
            *output = fold.apply(left.elements(row, name)?, right.elements(row, name)?);
        }
    }
    let validity = result.validity_mut();
    for row in nulls {
        validity.set_invalid(row, count);
    }
    if count == 1 {
        result.make_constant();
    }
    Ok(())
}

/// DuckDB's `ArrayGenericBinaryBind`: both arguments become arrays of a common float type.
fn bind_array_binary(function: &mut ScalarFunction, input: &BindInput<'_>) -> BindResult {
    let (left, right) = (&input.argument_types[0], &input.argument_types[1]);
    let unknown = |ty: &LogicalType| ty.id() == LogicalTypeId::Unknown;
    if unknown(left) && unknown(right) {
        function.arguments = vec![right.clone(), left.clone()];
        function.return_type = LogicalType::simple(LogicalTypeId::Unknown);
        return Ok(None);
    }
    let left = if unknown(left) {
        right.clone()
    } else {
        left.clone()
    };
    let right = if unknown(right) {
        left.clone()
    } else {
        right.clone()
    };
    let name = sql_identifier_bytes(function.name.as_bytes());
    let (Some((left_child, left_size)), Some((right_child, right_size))) =
        (left.array_child(), right.array_child())
    else {
        return Err(Error::invalid_input(roastedduck_common::byte_format!(
            "{name}: Arguments must be arrays of FLOAT or DOUBLE"
        )));
    };
    if left_size != right_size {
        return Err(Error::binder(roastedduck_common::byte_format!(
            "{name}: Array arguments must be of the same size"
        )));
    }
    let common = LogicalType::try_max_logical_type(left_child, right_child).ok_or_else(|| {
        Error::binder(roastedduck_common::byte_format!(
            "{name}: Cannot infer common element type (left = '{left_child}', right = '{right_child}')"
        ))
    })?;
    if !matches!(common.id(), LogicalTypeId::Float | LogicalTypeId::Double) {
        return Err(Error::binder(roastedduck_common::byte_format!(
            "{name}: Arguments must be arrays of FLOAT or DOUBLE"
        )));
    }
    function.arguments = vec![
        LogicalType::array(common.clone(), left_size),
        LogicalType::array(common, right_size),
    ];
    Ok(None)
}

fn array_fold_set(name: &'static str, fold: Fold) -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new(name);
    for ty in [LogicalType::FLOAT, LogicalType::DOUBLE] {
        let array = LogicalType::array(ty.clone(), 0);
        let float = ty.id() == LogicalTypeId::Float;
        set.add(
            ScalarFunction::new(name, vec![array.clone(), array], ty, move |args, _, result| {
                if float {
                    array_fold::<f32>(args, result, name, fold)
                } else {
                    array_fold::<f64>(args, result, name, fold)
                }
            })
            .with_bind(bind_array_binary),
        );
    }
    // Every array fold can throw (`AddArrayFoldFunction` calls `SetFallible`).
    set.fallible()
}

/// DuckDB's `ArrayFixedCombine` with the cross product.
fn array_cross<T: Float>(args: &DataChunk, result: &mut Vector) -> Result<()> {
    const NAME: &str = "array_cross_product";
    let count = args.len();
    let (left, right) = (
        contiguous(args.column(0), count),
        contiguous(args.column(1), count),
    );
    let left = ArrayInput::<T>::new(&left, "left")?;
    let right = ArrayInput::<T>::new(&right, "right")?;
    let element = result
        .logical_type()
        .array_child()
        .map(|(child, _)| child.clone())
        .ok_or_else(|| Error::internal("array_cross_product result is not an ARRAY"))?;
    let mut child = Vector::flat(element, (count * 3).max(1));
    child.reset_flat(count * 3);
    let mut nulls = Vec::new();
    for (row, output) in child
        .values_mut::<T>()
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .take(count)
        .enumerate()
    {
        if left.is_null(row) || right.is_null(row) {
            nulls.push(row);
        } else {
            output.copy_from_slice(&cross_product(
                left.elements(row, NAME)?,
                right.elements(row, NAME)?,
            ));
        }
    }
    let mut output = Vector::flat(result.logical_type().clone(), count.max(1));
    output.set_array_child(child);
    let validity = output.validity_mut();
    for row in nulls {
        validity.set_invalid(row, count);
    }
    if count == 1 {
        output.make_constant();
    }
    *result = output;
    Ok(())
}

fn array_cross_product_set() -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new("array_cross_product");
    let float = LogicalType::array(LogicalType::FLOAT, 3);
    let double = LogicalType::array(LogicalType::DOUBLE, 3);
    set.add(ScalarFunction::new(
        "array_cross_product",
        vec![float.clone(), float.clone()],
        float,
        |args, _, result| array_cross::<f32>(args, result),
    ));
    set.add(ScalarFunction::new(
        "array_cross_product",
        vec![double.clone(), double.clone()],
        double,
        |args, _, result| array_cross::<f64>(args, result),
    ));
    set.fallible()
}

/// The elements of all lists, one after the other.
fn list_elements<'a>(lists: &ListInput<'a>, name: &str, side: &str) -> Result<Cow<'a, Vector>> {
    let child = match lists.child.kind() {
        VectorKind::Flat => Cow::Borrowed(lists.child),
        _ => Cow::Owned(lists.child.flattened(lists.child_size)),
    };
    let validity = child.validity();
    if !validity.is_all_valid() && (0..lists.child_size).any(|index| !validity.is_valid(index)) {
        return Err(null_argument(name, side));
    }
    Ok(child)
}

/// Where the elements of a list are.
fn range(entry: ListEntry) -> Range<usize> {
    entry.offset as usize..(entry.offset + entry.length) as usize
}

/// DuckDB's `ListGenericFold`.
fn list_fold<T: Float>(args: &DataChunk, result: &mut Vector, name: &str, fold: Fold) -> Result<()> {
    let count = args.len();
    let constant = args.columns().iter().all(Vector::is_constant);
    let rows = if constant { 1 } else { count };
    let left_lists = addressable(args.column(0), count);
    let right_lists = addressable(args.column(1), count);
    let left = ListInput::new(&left_lists)?;
    let right = ListInput::new(&right_lists)?;
    let left_child = list_elements(&left, name, "left")?;
    let right_child = list_elements(&right, name, "right")?;
    let (left_values, right_values) = (left_child.values::<T>(), right_child.values::<T>());
    result.reset_flat(rows);
    let mut nulls = Vec::new();
    for (row, output) in result.values_mut::<T>().iter_mut().take(rows).enumerate() {
        let (Some(l), Some(r)) = (left.get(row), right.get(row)) else {
            nulls.push(row);
            continue;
        };
        if l.length != r.length {
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "{}: list dimensions must be equal, got left length '{}' and right length '{}'",
                sql_identifier_bytes(name.as_bytes()),
                l.length,
                r.length
            )));
        }
        if !fold.allows_empty() && l.length == 0 {
            nulls.push(row);
            continue;
        }
        *output = fold.apply(&left_values[range(l)], &right_values[range(r)]);
    }
    let validity = result.validity_mut();
    for row in nulls {
        validity.set_invalid(row, rows);
    }
    if constant {
        result.make_constant();
    }
    Ok(())
}

fn list_fold_set(name: &'static str, fold: Fold) -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new(name);
    for ty in [LogicalType::FLOAT, LogicalType::DOUBLE] {
        let list = LogicalType::list(ty.clone());
        let float = ty.id() == LogicalTypeId::Float;
        set.add(ScalarFunction::new(
            name,
            vec![list.clone(), list],
            ty,
            move |args, _, result| {
                if float {
                    list_fold::<f32>(args, result, name, fold)
                } else {
                    list_fold::<f64>(args, result, name, fold)
                }
            },
        ));
    }
    set.fallible()
}

/// Every vector distance function set. The aliases are sets of their own, because the errors
/// name the function that was called.
pub fn distance_functions() -> Vec<ScalarFunctionSet> {
    let mut sets = vec![array_cross_product_set()];
    sets.extend(
        [
            ("array_cosine_similarity", Fold::CosineSimilarity),
            ("array_cosine_distance", Fold::CosineDistance),
            ("array_distance", Fold::Distance),
            ("array_dot_product", Fold::InnerProduct),
            ("array_inner_product", Fold::InnerProduct),
            ("array_negative_dot_product", Fold::NegativeInnerProduct),
            ("array_negative_inner_product", Fold::NegativeInnerProduct),
        ]
        .map(|(name, fold)| array_fold_set(name, fold)),
    );
    sets.extend(
        [
            ("<=>", Fold::CosineDistance),
            ("list_cosine_distance", Fold::CosineDistance),
            ("list_cosine_similarity", Fold::CosineSimilarity),
            ("<->", Fold::Distance),
            ("list_distance", Fold::Distance),
            ("list_dot_product", Fold::InnerProduct),
            ("list_inner_product", Fold::InnerProduct),
            ("list_negative_dot_product", Fold::NegativeInnerProduct),
            ("list_negative_inner_product", Fold::NegativeInnerProduct),
        ]
        .map(|(name, fold)| list_fold_set(name, fold)),
    );
    sets
}
