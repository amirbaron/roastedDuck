//! Generic vectorised kernels (DuckDB's `UnaryExecutor` / `BinaryExecutor`).
//!
//! Each helper specialises on the input representations: constant inputs produce a
//! constant result, flat inputs without NULLs run a tight loop the compiler can
//! auto-vectorise, and everything else goes through the selection-aware generic path.

use std::convert::Infallible;

use roastedduck_common::{Error, Result};

use crate::{Gather, ListEntry, NativeType, SelectionVector, ValidityMask, Vector, VectorKind};

fn is_constant(vector: &Vector) -> bool {
    vector.kind() == VectorKind::Constant
}

/// Applies `f` to every non-NULL row of `input`, writing into `result`.
/// NULL rows produce NULL.
pub fn unary<I, O>(input: &Vector, count: usize, result: &mut Vector, mut f: impl FnMut(I) -> O)
where
    I: NativeType,
    O: NativeType,
{
    // `Infallible` errors compile to nothing, so the loops stay free of early exits and
    // can be vectorised.
    let Ok(()) = unary_impl::<I, O, Infallible>(input, count, result, |value| Ok(f(value)));
}

/// Like [`unary`], but `f` may fail; the first error aborts the kernel.
pub fn try_unary<I, O>(
    input: &Vector,
    count: usize,
    result: &mut Vector,
    f: impl FnMut(I) -> Result<O>,
) -> Result<()>
where
    I: NativeType,
    O: NativeType,
{
    unary_impl(input, count, result, f)
}

fn unary_impl<I, O, E>(
    input: &Vector,
    count: usize,
    result: &mut Vector,
    mut f: impl FnMut(I) -> std::result::Result<O, E>,
) -> std::result::Result<(), E>
where
    I: NativeType,
    O: NativeType,
{
    if is_constant(input) {
        result.reset_flat(1);
        match input.unified::<I>().get(0) {
            Some(value) => result.values_mut::<O>()[0] = f(value)?,
            None => result.validity_mut().set_invalid(0, 1),
        }
        result.make_constant();
        return Ok(());
    }
    result.reset_flat(count);
    let input = input.unified::<I>();
    let out = result.values_mut::<O>();
    if input.validity.is_all_valid() {
        if let crate::Sel::Identity = input.sel {
            for (out, &value) in out[..count].iter_mut().zip(&input.values[..count]) {
                *out = f(value)?;
            }
        } else if let crate::Sel::Indices(indices) = input.sel {
            // A dictionary (e.g. a filtered scan): no per-row selection dispatch.
            for (out, value) in out
                .iter_mut()
                .zip(Gather::new(input.values, &indices[..count]).iter())
            {
                *out = f(value)?;
            }
        } else {
            for (row, out) in out[..count].iter_mut().enumerate() {
                *out = f(input.values[input.slot(row)])?;
            }
        }
        return Ok(());
    }
    if let (crate::Sel::Identity, Some(words)) = (input.sel, input.validity.words()) {
        // Flat with NULLs (`ExecuteFlat`): the result shares the input's mask, and `f`
        // runs on the valid rows a validity word at a time.
        for (block, (out, values)) in out[..count]
            .chunks_mut(64)
            .zip(input.values[..count].chunks(64))
            .enumerate()
        {
            let word = words.get(block).copied().unwrap_or(u64::MAX);
            if word == u64::MAX {
                for (out, &value) in out.iter_mut().zip(values) {
                    *out = f(value)?;
                }
            } else if word != 0 {
                for (bit, (out, &value)) in out.iter_mut().zip(values).enumerate() {
                    if word >> bit & 1 == 1 {
                        *out = f(value)?;
                    }
                }
            }
        }
        let validity = input.validity.clone();
        result.set_validity(validity);
        return Ok(());
    }
    let mut nulls = Vec::new();
    for (row, out) in out[..count].iter_mut().enumerate() {
        match input.get(row) {
            Some(value) => *out = f(value)?,
            None => nulls.push(row),
        }
    }
    result.validity_mut().set_all_invalid(nulls, count);
    Ok(())
}

/// Applies `f` to every row where both inputs are non-NULL.
pub fn binary<L, R, O>(
    left: &Vector,
    right: &Vector,
    count: usize,
    result: &mut Vector,
    mut f: impl FnMut(L, R) -> O,
) where
    L: NativeType,
    R: NativeType,
    O: NativeType,
{
    // See `unary`: no error path, so the loops can be vectorised.
    let Ok(()) = binary_impl::<L, R, O, Infallible>(left, right, count, result, |l, r| Ok(f(l, r)));
}

/// Like [`binary`], but `f` may fail; the first error aborts the kernel.
pub fn try_binary<L, R, O>(
    left: &Vector,
    right: &Vector,
    count: usize,
    result: &mut Vector,
    f: impl FnMut(L, R) -> Result<O>,
) -> Result<()>
where
    L: NativeType,
    R: NativeType,
    O: NativeType,
{
    binary_impl(left, right, count, result, f)
}

fn binary_impl<L, R, O, E>(
    left: &Vector,
    right: &Vector,
    count: usize,
    result: &mut Vector,
    mut f: impl FnMut(L, R) -> std::result::Result<O, E>,
) -> std::result::Result<(), E>
where
    L: NativeType,
    R: NativeType,
    O: NativeType,
{
    if is_constant(left) && is_constant(right) {
        result.reset_flat(1);
        match (left.unified::<L>().get(0), right.unified::<R>().get(0)) {
            (Some(l), Some(r)) => result.values_mut::<O>()[0] = f(l, r)?,
            _ => result.validity_mut().set_invalid(0, 1),
        }
        result.make_constant();
        return Ok(());
    }
    result.reset_flat(count);
    let (lu, ru) = (left.unified::<L>(), right.unified::<R>());
    // A constant NULL on either side makes every row NULL.
    if (is_constant(left) && !lu.is_valid(0)) || (is_constant(right) && !ru.is_valid(0)) {
        *result.validity_mut() = ValidityMask::from_words(vec![0; count.div_ceil(64)]);
        return Ok(());
    }
    let out = result.values_mut::<O>();
    let all_valid = lu.validity.is_all_valid() && ru.validity.is_all_valid();
    if all_valid {
        match (lu.sel, ru.sel) {
            (crate::Sel::Identity, crate::Sel::Identity) => {
                for ((out, &l), &r) in out[..count]
                    .iter_mut()
                    .zip(&lu.values[..count])
                    .zip(&ru.values[..count])
                {
                    *out = f(l, r)?;
                }
            }
            (crate::Sel::Identity, crate::Sel::Constant) => {
                let r = ru.values[0];
                for (out, &l) in out[..count].iter_mut().zip(&lu.values[..count]) {
                    *out = f(l, r)?;
                }
            }
            (crate::Sel::Constant, crate::Sel::Identity) => {
                let l = lu.values[0];
                for (out, &r) in out[..count].iter_mut().zip(&ru.values[..count]) {
                    *out = f(l, r)?;
                }
            }
            // Dictionaries (e.g. filtered scans): no per-row selection dispatch.
            (crate::Sel::Indices(left), crate::Sel::Indices(right)) => {
                let left = Gather::new(lu.values, &left[..count]);
                let right = Gather::new(ru.values, &right[..count]);
                for ((out, l), r) in out.iter_mut().zip(left.iter()).zip(right.iter()) {
                    *out = f(l, r)?;
                }
            }
            (crate::Sel::Indices(left), crate::Sel::Constant) => {
                let r = ru.values[0];
                for (out, l) in out.iter_mut().zip(Gather::new(lu.values, &left[..count]).iter()) {
                    *out = f(l, r)?;
                }
            }
            (crate::Sel::Constant, crate::Sel::Indices(right)) => {
                let l = lu.values[0];
                for (out, r) in out.iter_mut().zip(Gather::new(ru.values, &right[..count]).iter()) {
                    *out = f(l, r)?;
                }
            }
            (crate::Sel::Indices(left), crate::Sel::Identity) => {
                let left = Gather::new(lu.values, &left[..count]);
                for ((out, l), &r) in out.iter_mut().zip(left.iter()).zip(&ru.values[..count]) {
                    *out = f(l, r)?;
                }
            }
            (crate::Sel::Identity, crate::Sel::Indices(right)) => {
                let right = Gather::new(ru.values, &right[..count]);
                for ((out, &l), r) in out.iter_mut().zip(&lu.values[..count]).zip(right.iter()) {
                    *out = f(l, r)?;
                }
            }
            _ => {
                for (row, out) in out[..count].iter_mut().enumerate() {
                    *out = f(lu.values[lu.slot(row)], ru.values[ru.slot(row)])?;
                }
            }
        }
        return Ok(());
    }
    let flat_or_constant = |sel: crate::Sel<'_>| matches!(sel, crate::Sel::Identity | crate::Sel::Constant);
    if flat_or_constant(lu.sel) && flat_or_constant(ru.sel) {
        // Flat (or valid constant) inputs with NULLs (`ExecuteFlat`): the result mask is
        // the inputs' masks combined, and `f` runs on the valid rows a word at a time.
        let left_constant = matches!(lu.sel, crate::Sel::Constant);
        let right_constant = matches!(ru.sel, crate::Sel::Constant);
        let left_words = if left_constant { None } else { lu.validity.words() };
        let right_words = if right_constant { None } else { ru.validity.words() };
        let validity = match (left_words, right_words) {
            (Some(left), Some(right)) => ValidityMask::from_words(
                (0..count.div_ceil(64))
                    .map(|word| {
                        left.get(word).copied().unwrap_or(u64::MAX)
                            & right.get(word).copied().unwrap_or(u64::MAX)
                    })
                    .collect(),
            ),
            (Some(_), None) => lu.validity.clone(),
            _ => ru.validity.clone(),
        };
        if let Some(words) = validity.words() {
            for (block, out) in out[..count].chunks_mut(64).enumerate() {
                let word = words.get(block).copied().unwrap_or(u64::MAX);
                if word == 0 {
                    continue;
                }
                let base = block * 64;
                for (bit, out) in out.iter_mut().enumerate() {
                    if word == u64::MAX || word >> bit & 1 == 1 {
                        let row = base + bit;
                        let l = lu.values[if left_constant { 0 } else { row }];
                        let r = ru.values[if right_constant { 0 } else { row }];
                        *out = f(l, r)?;
                    }
                }
            }
        }
        result.set_validity(validity);
        return Ok(());
    }
    let mut nulls = Vec::new();
    for (row, out) in out[..count].iter_mut().enumerate() {
        match (lu.get(row), ru.get(row)) {
            (Some(l), Some(r)) => *out = f(l, r)?,
            _ => nulls.push(row),
        }
    }
    result.validity_mut().set_all_invalid(nulls, count);
    Ok(())
}

/// Writes row `i` of `source` (for `i < positions.len()`) into row `positions[i]` of
/// `target`, a flat vector of the same type (DuckDB's `FillSwitch`). A written row is NULL if the
/// row of `source` is, whatever it was before.
pub fn scatter(source: &Vector, target: &mut Vector, positions: &[u32]) -> Result<()> {
    fn typed<T: NativeType>(source: &Vector, target: &mut Vector, positions: &[u32]) {
        let src = source.unified::<T>();
        let data = target.values_mut::<T>();
        let capacity = data.len();
        let mut any_null = false;
        for (row, &position) in positions.iter().enumerate() {
            match src.get(row) {
                Some(value) => data[position as usize] = value,
                None => any_null = true,
            }
        }
        if any_null || !target.validity().is_all_valid() {
            // The validity in one pass over the words, not a copy-on-write check per row.
            let words = target.validity_mut().ensure_writable(capacity);
            for (row, &position) in positions.iter().enumerate() {
                let position = position as usize;
                let bit = 1 << (position % 64);
                if src.is_valid(row) {
                    words[position / 64] |= bit;
                } else {
                    words[position / 64] &= !bit;
                }
            }
        }
    }
    use crate::PhysicalType as P;
    match source.logical_type().physical_type() {
        P::Bool => typed::<bool>(source, target, positions),
        P::Int8 => typed::<i8>(source, target, positions),
        P::Int16 => typed::<i16>(source, target, positions),
        P::Int32 => typed::<i32>(source, target, positions),
        P::Int64 => typed::<i64>(source, target, positions),
        P::Int128 => typed::<i128>(source, target, positions),
        P::UInt8 => typed::<u8>(source, target, positions),
        P::UInt16 => typed::<u16>(source, target, positions),
        P::UInt32 => typed::<u32>(source, target, positions),
        P::UInt64 => typed::<u64>(source, target, positions),
        P::UInt128 => typed::<u128>(source, target, positions),
        P::Float => typed::<f32>(source, target, positions),
        P::Double => typed::<f64>(source, target, positions),
        P::Varchar => {
            typed::<crate::StringT>(source, target, positions);
            target.add_heap_references(source);
        }
        P::Struct | P::List | P::Array => {
            let source = source.flattened(positions.len());
            let (rows, positions) = valid_rows(&source, target, positions);
            scatter_nested(&source, target, &rows, &positions)?;
        }
        _ => {
            for (row, &position) in positions.iter().enumerate() {
                target.set_value(position as usize, &source.get_value(row))?;
            }
        }
    }
    Ok(())
}

/// Gives the rows at `positions` of `target` the validity of the rows of `source`. Returns the valid
/// rows and their positions.
fn valid_rows(source: &Vector, target: &mut Vector, positions: &[u32]) -> (Vec<u32>, Vec<u32>) {
    let mut rows = Vec::with_capacity(positions.len());
    let mut valid_positions = Vec::with_capacity(positions.len());
    let overwrites_nulls = !target.validity().is_all_valid();
    for (row, &position) in (0..).zip(positions) {
        if source.is_null(row as usize) {
            target.set_null(position as usize);
            continue;
        }
        if overwrites_nulls {
            target.validity_mut().set_valid(position as usize);
        }
        rows.push(row);
        valid_positions.push(position);
    }
    (rows, valid_positions)
}

/// [`scatter`] of the values below the rows `rows` of a flat nested vector.
fn scatter_nested(source: &Vector, target: &mut Vector, rows: &[u32], positions: &[u32]) -> Result<()> {
    let child_missing = || Error::internal("nested vector without a child");
    match source.logical_type().physical_type() {
        crate::PhysicalType::Struct => {
            let sources = source.struct_children().ok_or_else(child_missing)?;
            let targets = target.struct_children_mut().ok_or_else(child_missing)?;
            for (source, target) in sources.iter().zip(targets) {
                scatter_rows(source, target, rows.to_vec(), positions)?;
            }
        }
        crate::PhysicalType::List => {
            let (elements, _) = source.list_child().ok_or_else(child_missing)?;
            let start = target.list_child().map_or(0, |(_, size)| size);
            let mut size = start;
            let mut selected = Vec::new();
            let entries = source.values::<ListEntry>();
            let new_entries = target.values_mut::<ListEntry>();
            for (&row, &position) in rows.iter().zip(positions) {
                let ListEntry { offset, length } = entries[row as usize];
                new_entries[position as usize] = ListEntry::new(size, length as usize);
                selected.extend((offset..offset + length).map(|element| element as u32));
                size += length as usize;
            }
            let child = target.list_child_mut().ok_or_else(child_missing)?;
            if child.row_capacity() < size {
                child.resize(size.max(child.row_capacity() * 2));
            }
            let element_positions: Vec<u32> = (start as u32..size as u32).collect();
            scatter_rows(elements, child, selected, &element_positions)?;
            target.set_list_size(size);
        }
        _ => {
            let (_, length) = source.logical_type().array_child().ok_or_else(child_missing)?;
            let elements_of = |rows: &[u32]| -> Vec<u32> {
                rows.iter()
                    .flat_map(|&row| row * length..(row + 1) * length)
                    .collect()
            };
            let elements = source.array_child().ok_or_else(child_missing)?;
            let child = target.array_child_mut().ok_or_else(child_missing)?;
            scatter_rows(elements, child, elements_of(rows), &elements_of(positions))?;
        }
    }
    Ok(())
}

fn scatter_rows(source: &Vector, target: &mut Vector, rows: Vec<u32>, positions: &[u32]) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    scatter(&source.slice(&SelectionVector::new(rows)), target, positions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LogicalType, Value};

    fn int_vector(values: &[Option<i32>]) -> Vector {
        let mut vector = Vector::flat(LogicalType::INTEGER, values.len());
        for (row, value) in values.iter().enumerate() {
            let value = value.map_or(Value::null(LogicalType::INTEGER), Value::integer);
            vector.set_value(row, &value).unwrap();
        }
        vector
    }

    #[test]
    fn scatter_writes_values_and_nulls() {
        let source = int_vector(&[Some(1), None, Some(3), None]);
        let mut target = int_vector(&[Some(10), Some(20), Some(30), Some(40), Some(50)]);
        scatter(&source, &mut target, &[4, 0, 2, 1]).unwrap();
        let values: Vec<_> = (0..5).map(|row| target.get_value(row)).collect();
        let null = Value::null(LogicalType::INTEGER);
        assert_eq!(
            values,
            vec![
                null.clone(),
                null,
                Value::integer(3),
                Value::integer(40),
                Value::integer(1)
            ]
        );
    }

    #[test]
    fn scatter_writes_nested_values() {
        let struct_type = LogicalType::struct_type(vec![("s".into(), LogicalType::VARCHAR)]);
        let list_type = LogicalType::list(struct_type.clone());
        let array_type = LogicalType::array(list_type.clone(), 2);
        let list = |texts: &[&str]| {
            let values = texts
                .iter()
                .map(|text| Value::struct_value(vec![("s".into(), Value::varchar(*text))]))
                .collect();
            Value::list(struct_type.clone(), values)
        };
        let array = |a, b| Value::array(list_type.clone(), vec![a, b]);
        let null = Value::null(array_type.clone());
        let rows = [
            array(list(&["a string longer than inline", "b"]), list(&[])),
            null.clone(),
            array(Value::null(list_type.clone()), list(&["c"])),
        ];
        let mut source = Vector::flat(array_type.clone(), rows.len());
        for (row, value) in rows.iter().enumerate() {
            source.set_value(row, value).unwrap();
        }
        let mut target = Vector::flat(array_type, 4);
        target.set_null(0);
        scatter(&source, &mut target, &[3, 1, 0]).unwrap();
        // Overwrites a value of the first call, and reads a dictionary.
        let sliced = source.slice(&SelectionVector::new(vec![2, 1]));
        scatter(&sliced, &mut target, &[3, 2]).unwrap();
        let values: Vec<_> = (0..4).map(|row| target.get_value(row)).collect();
        assert_eq!(values, [rows[2].clone(), null.clone(), null, rows[2].clone()]);
    }

    /// The fields of a NULL struct are NULL. A value written over it has its own.
    #[test]
    fn scatter_over_a_null_struct_writes_its_fields() {
        let ty = LogicalType::struct_type(vec![
            ("a".into(), LogicalType::INTEGER),
            ("b".into(), LogicalType::VARCHAR),
        ]);
        let value = |a, b| Value::struct_value(vec![("a".into(), a), ("b".into(), b)]);
        let first = value(Value::integer(1), Value::null(LogicalType::VARCHAR));
        let second = value(Value::null(LogicalType::INTEGER), Value::varchar("b"));
        let mut source = Vector::flat(ty.clone(), 2);
        source.set_value(0, &first).unwrap();
        source.set_value(1, &second).unwrap();
        let mut target = source.select_rows(&[None, None, Some(1)]);
        scatter(&source, &mut target, &[0, 1]).unwrap();
        let values: Vec<_> = (0..3).map(|row| target.get_value(row)).collect();
        assert_eq!(values, [first, second.clone(), second]);
    }

    #[test]
    fn binary_handles_every_representation() {
        let left = int_vector(&[Some(1), Some(2), None, Some(4)]);
        let right = Vector::constant(&Value::integer(10)).unwrap();
        let mut result = Vector::flat(LogicalType::INTEGER, 0);
        binary::<i32, i32, i32>(&left, &right, 4, &mut result, |l, r| l + r);
        let values: Vec<_> = (0..4).map(|row| result.get_value(row)).collect();
        assert_eq!(
            values,
            vec![
                Value::integer(11),
                Value::integer(12),
                Value::null(LogicalType::INTEGER),
                Value::integer(14)
            ]
        );

        let sliced = left.slice(&SelectionVector::new(vec![3, 0]));
        binary::<i32, i32, i32>(&sliced, &sliced, 2, &mut result, |l, r| l * r);
        assert_eq!(result.get_value(0), Value::integer(16));
        assert_eq!(result.get_value(1), Value::integer(1));

        let null = Vector::constant(&Value::null(LogicalType::INTEGER)).unwrap();
        binary::<i32, i32, i32>(&left, &null, 4, &mut result, |l, r| l + r);
        assert!((0..4).all(|row| result.is_null(row)));
    }

    #[test]
    fn constants_stay_constant() {
        let input = Vector::constant(&Value::integer(20)).unwrap();
        let mut result = Vector::flat(LogicalType::BIGINT, 0);
        unary::<i32, i64>(&input, 2048, &mut result, |v| i64::from(v) * 2);
        assert_eq!(result.kind(), VectorKind::Constant);
        assert_eq!(result.get_value(1000), Value::bigint(40));
    }
}
