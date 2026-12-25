//! DuckDB 2.0.1's whole-document JSON functions: `json_strip_nulls` (`json_strip_nulls.cpp`),
//! `json_normalize` (`json_normalize.cpp`), `json_deep_merge` (`json_deep_merge.cpp`) and
//! `json_merge_patch_diff` (`json_merge_patch_diff.cpp`).
//!
//! DuckDB walks the documents with explicit stacks; the recursions here grow the stack
//! instead ([`roastedduck_common::stack::grow`]) and visit the values in the same order.

use roastedduck_common::Result;
use roastedduck_common::stack::grow;
use roastedduck_function::{FunctionState, NullHandling, ScalarFunction, ScalarFunctionSet};
use roastedduck_types::{DataChunk, LogicalType, Vector};

use crate::json_common::read_document;
use crate::json_executors::{ColumnBuilder, StrBuilder, StrInput, addressable, all_constant, local_arena};
use crate::json_type;
use crate::yyjson::{Doc, JsonArena, MutVal, ValId, ValType};

/// Runs `row` over every row of a call whose arguments are JSON strings (NULL → `None`),
/// building a column of `ty`.
fn execute_rows(
    args: &DataChunk,
    state: &mut FunctionState,
    result: &mut Vector,
    ty: &LogicalType,
    mut row: impl FnMut(&mut JsonArena, &[Option<&[u8]>], &mut StrBuilder) -> Result<()>,
) -> Result<()> {
    let constant = all_constant(args);
    let rows = if constant { 1 } else { args.len() };
    let columns: Vec<_> = args
        .columns()
        .iter()
        .map(|column| addressable(column, rows))
        .collect();
    let inputs: Vec<StrInput<'_>> = columns.iter().map(|column| StrInput::new(column)).collect();
    let arena = local_arena(state);
    let mut builder = StrBuilder::default();
    let mut values = Vec::with_capacity(inputs.len());
    for index in 0..rows {
        values.clear();
        values.extend(inputs.iter().map(|input| input.get(index)));
        arena.reset();
        row(arena, &values, &mut builder)?;
    }
    *result = builder.finish(ty)?;
    if constant {
        result.make_constant();
    }
    Ok(())
}

/// Reads `json` as a mutable value (`yyjson_doc_mut_copy` of `JSONCommon::ReadDocument`).
fn read_mut(arena: &mut JsonArena, json: &[u8]) -> Result<MutVal> {
    let doc = read_document(arena, json)?;
    Ok(MutVal::from_doc(&arena.doc(), doc.root))
}

/// `StripNulls`: removes every object key whose value is null, recursively (array elements
/// are kept, but their objects are stripped too).
fn strip_nulls(value: &mut MutVal) {
    grow(|| match value {
        MutVal::Obj(pairs) => {
            pairs.retain(|(_, child)| !matches!(child, MutVal::Null));
            for (_, child) in pairs {
                strip_nulls(child);
            }
        }
        MutVal::Arr(elements) => elements.iter_mut().for_each(strip_nulls),
        _ => {}
    });
}

/// `StripNullsFunction`.
fn strip_nulls_rows(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    execute_rows(args, state, result, &json_type(), |arena, values, builder| {
        let Some(json) = values[0] else {
            builder.push_null();
            return Ok(());
        };
        let mut root = read_mut(arena, json)?;
        strip_nulls(&mut root);
        builder.push_with(|buf| root.write(buf));
        Ok(())
    })
}

/// `JSONFunctions::GetStripNullsFunction`: `json_strip_nulls(json JSON) -> JSON`.
pub(crate) fn strip_nulls_function() -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new("json_strip_nulls");
    set.add(ScalarFunction::new(
        "json_strip_nulls",
        vec![json_type()],
        json_type(),
        strip_nulls_rows,
    ));
    set
}

/// `SortKeys`: sorts the keys of every object by their bytes, recursively.
fn sort_keys(value: &mut MutVal) {
    grow(|| match value {
        MutVal::Obj(pairs) => {
            if pairs.len() > 1 {
                pairs.sort_by(|(a, _), (b, _)| a.cmp(b));
            }
            for (_, child) in pairs {
                sort_keys(child);
            }
        }
        MutVal::Arr(elements) => elements.iter_mut().for_each(sort_keys),
        _ => {}
    });
}

/// `NormalizeFunction`: the document with sorted keys, minified.
fn normalize_rows(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    execute_rows(args, state, result, &LogicalType::VARCHAR, |arena, values, builder| {
        let Some(json) = values[0] else {
            builder.push_null();
            return Ok(());
        };
        let mut root = read_mut(arena, json)?;
        sort_keys(&mut root);
        builder.push_with(|buf| root.write(buf));
        Ok(())
    })
}

/// `JSONFunctions::GetNormalizeFunction`: `json_normalize(json JSON) -> VARCHAR`.
pub(crate) fn normalize_function() -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new("json_normalize");
    set.add(ScalarFunction::new(
        "json_normalize",
        vec![json_type()],
        LogicalType::VARCHAR,
        normalize_rows,
    ));
    set
}

/// `DeepMerge`: a coalescing merge; a null patch value keeps the original, other patch
/// values overwrite, and objects merge key by key.
fn deep_merge(orig: &MutVal, patch: &MutVal) -> MutVal {
    let (MutVal::Obj(orig_pairs), MutVal::Obj(patch_pairs)) = (orig, patch) else {
        if matches!(patch, MutVal::Null) {
            return orig.clone();
        }
        return patch.clone();
    };
    grow(|| {
        let mut builder = Vec::new();
        // Original keys the patch does not have, or has as null.
        for (key, orig_value) in orig_pairs {
            if patch.obj_get(key).is_none_or(|value| matches!(value, MutVal::Null)) {
                builder.push((key.clone(), orig_value.clone()));
            }
        }
        // The patch's non-null keys.
        for (key, patch_value) in patch_pairs {
            if matches!(patch_value, MutVal::Null) {
                continue;
            }
            let value = match orig.obj_get(key) {
                Some(orig_value @ MutVal::Obj(_)) if matches!(patch_value, MutVal::Obj(_)) => {
                    deep_merge(orig_value, patch_value)
                }
                _ => patch_value.clone(),
            };
            builder.push((key.clone(), value));
        }
        MutVal::Obj(builder)
    })
}

/// `DeepMergeFunction` (and `MergePatchFunction`'s NULL rules): a NULL argument makes the
/// result NULL, a NULL first value takes the next argument.
fn deep_merge_rows(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    execute_rows(args, state, result, &json_type(), |arena, values, builder| {
        let mut orig = match values[0] {
            Some(json) => Some(read_mut(arena, json)?),
            None => None,
        };
        for value in &values[1..] {
            let patch = match value {
                Some(json) => Some(read_mut(arena, json)?),
                None => None,
            };
            orig = match (orig, patch) {
                (_, None) => None,
                (None, Some(patch)) => Some(patch),
                (Some(orig), Some(patch)) => Some(deep_merge(&orig, &patch)),
            };
        }
        match orig {
            Some(value) => builder.push_with(|buf| value.write(buf)),
            None => builder.push_null(),
        }
        Ok(())
    })
}

/// `JSONFunctions::GetDeepMergeFunction`: `json_deep_merge(json1, json2, args...)`.
pub(crate) fn deep_merge_function() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "json_deep_merge",
        vec![json_type(), json_type()],
        json_type(),
        deep_merge_rows,
    );
    function.varargs = Some(json_type());
    function.null_handling = NullHandling::Special;
    function.set_fallible();
    let mut set = ScalarFunctionSet::new("json_deep_merge");
    set.add(function);
    set
}

/// `ComputeDiff`: the merge patch turning object `old` into object `new` (removed keys
/// as null, changed or added keys with their new value, nested objects diffed), `None`
/// when nothing changed.
fn compute_diff(doc: &Doc<'_>, old: ValId, new: ValId) -> Option<MutVal> {
    grow(|| {
        let mut builder = Vec::new();
        for (key, _) in doc.obj_iter(old) {
            let key = doc.str(key);
            if doc.obj_getn(new, key).is_none() {
                builder.push((key.to_vec(), MutVal::Null));
            }
        }
        for (key, new_child) in doc.obj_iter(new) {
            let key = doc.str(key);
            let old_child = doc.obj_getn(old, key);
            match old_child {
                Some(old_child)
                    if doc.get_type(old_child) == ValType::Obj && doc.get_type(new_child) == ValType::Obj =>
                {
                    if let Some(diff) = compute_diff(doc, old_child, new_child) {
                        builder.push((key.to_vec(), diff));
                    }
                }
                Some(old_child) if doc.equals(old_child, doc, new_child) => {}
                _ => builder.push((key.to_vec(), MutVal::from_doc(doc, new_child))),
            }
        }
        (!builder.is_empty()).then_some(MutVal::Obj(builder))
    })
}

/// `MergePatchDiffFunction`: NULL for a NULL new document; the new document for a NULL
/// old one; otherwise the minimal merge patch (`{}` for equal objects, the new value when
/// either is not an object).
fn merge_patch_diff_rows(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    execute_rows(args, state, result, &json_type(), |arena, values, builder| {
        let Some(new_json) = values[1] else {
            builder.push_null();
            return Ok(());
        };
        let new_doc = read_document(arena, new_json)?;
        let Some(old_json) = values[0] else {
            let doc = arena.doc();
            builder.push_with(|buf| MutVal::from_doc(&doc, new_doc.root).write(buf));
            return Ok(());
        };
        let old_doc = read_document(arena, old_json)?;
        let doc = arena.doc();
        let diff = if doc.get_type(old_doc.root) == ValType::Obj && doc.get_type(new_doc.root) == ValType::Obj {
            compute_diff(&doc, old_doc.root, new_doc.root).unwrap_or(MutVal::Obj(Vec::new()))
        } else {
            MutVal::from_doc(&doc, new_doc.root)
        };
        builder.push_with(|buf| diff.write(buf));
        Ok(())
    })
}

/// `JSONFunctions::GetMergePatchDiffFunction`: `json_merge_patch_diff(old JSON, new JSON)`.
pub(crate) fn merge_patch_diff_function() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "json_merge_patch_diff",
        vec![json_type(), json_type()],
        json_type(),
        merge_patch_diff_rows,
    );
    function.null_handling = NullHandling::Special;
    function.set_fallible();
    let mut set = ScalarFunctionSet::new("json_merge_patch_diff");
    set.add(function);
    set
}
