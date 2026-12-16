//! DuckDB 2.0.1's `json_set`, `json_insert`, `json_replace` and `json_remove`
//! (`json_modify.cpp`): modify a document at a `JSONPath` (`$...`), a bare key, or a JSON
//! pointer (`/...`).

use std::any::Any;
use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_function::{BindInput, FunctionData, FunctionState, ScalarFunction, ScalarFunctionSet};
use roastedduck_types::{DataChunk, LogicalType, Vector};

use crate::json_common::{PathElement, parse_path_elements, read_document};
use crate::json_executors::{ColumnBuilder, StrBuilder, StrInput, addressable, all_constant, local_arena};
use crate::json_type;
use crate::yyjson::{MutVal, mut_ptr_get, mut_ptr_put, mut_ptr_remove, mut_ptr_replace, obj_put};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModifyType {
    Set,
    Insert,
    Replace,
    Remove,
}

/// `ParseModifyPath`: a `JSONPath` (wildcards refused) or a bare key; the empty path
/// addresses the whole document.
fn parse_modify_path(path: &[u8], binder: bool) -> Result<Vec<PathElement>> {
    if path.is_empty() {
        return Ok(Vec::new());
    }
    if path[0] != b'$' {
        return Ok(vec![PathElement::Key(path.to_vec())]);
    }
    let elements = parse_path_elements(path, binder)?;
    if elements
        .iter()
        .any(|element| matches!(element, PathElement::Wildcard | PathElement::RecursiveWildcard))
    {
        return Err(Error::invalid_input(
            "JSON path wildcards are not supported in JSON modification functions",
        ));
    }
    Ok(elements)
}

/// `JSONModifyFunctionData`: a constant path, parsed once when it is not a JSON pointer.
#[derive(Debug, PartialEq, Eq)]
struct ModifyBindData {
    constant: bool,
    path: Vec<u8>,
    /// The parsed constant path; `None` when it is not constant, a pointer, or invalid
    /// (then the error surfaces per row, so TRY and unreached branches stay silent).
    elements: Option<Vec<PathElement>>,
}

impl ModifyBindData {
    fn new(constant: bool, path: Vec<u8>) -> Self {
        let elements = (constant && path.first() != Some(&b'/'))
            .then(|| parse_modify_path(&path, true).ok())
            .flatten();
        Self {
            constant,
            path,
            elements,
        }
    }
}

impl FunctionData for ModifyBindData {
    fn equals(&self, other: &dyn FunctionData) -> bool {
        other
            .as_any()
            .downcast_ref::<Self>()
            .is_some_and(|other| self.constant == other.constant && self.path == other.path)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// `JSONModifyFunctionData::Bind`: a foldable non-NULL path is constant.
#[allow(clippy::unnecessary_wraps, reason = "the signature of a bind callback")]
fn bind_modify(_: &mut ScalarFunction, input: &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> {
    let path = match input.constants.get(1) {
        Some(Some(value)) if !value.is_null() => Some(value.to_varchar_bytes()?.into_bytes()),
        _ => None,
    };
    Ok(Some(Arc::new(match path {
        Some(path) => ModifyBindData::new(true, path),
        None => ModifyBindData::new(false, Vec::new()),
    })))
}

/// `ResolveArrayPosition`: the position an index element addresses, if in range (the
/// length itself, appending, included).
fn array_position(len: usize, element: &PathElement) -> Option<usize> {
    let len = len as u64;
    let position = match element {
        PathElement::Index(index) => *index,
        PathElement::ReverseIndex(index) => len.checked_sub(*index)?,
        PathElement::Append => len,
        _ => return None,
    };
    if position > len {
        return None;
    }
    usize::try_from(position).ok()
}

/// `AttachChild`: a created container goes under its key, or at the end of an array.
fn attach_child(parent: &mut MutVal, element: &PathElement, child: MutVal) {
    match (parent, element) {
        (MutVal::Obj(pairs), PathElement::Key(key)) => obj_put(pairs, key, Some(child)),
        (MutVal::Arr(elements), _) => elements.push(child),
        _ => {}
    }
}

/// `ApplyModify`: the modification at the final path element of `parent`; whether the
/// document changed.
fn apply_modify(parent: &mut MutVal, element: &PathElement, kind: ModifyType, new_val: &MutVal) -> bool {
    if let PathElement::Key(key) = element {
        let MutVal::Obj(pairs) = parent else {
            return false;
        };
        let exists = parent_has_key(pairs, key);
        match kind {
            ModifyType::Insert if exists => false,
            ModifyType::Replace | ModifyType::Remove if !exists => false,
            ModifyType::Remove => {
                obj_put(pairs, key, None);
                true
            }
            _ => {
                obj_put(pairs, key, Some(new_val.clone()));
                true
            }
        }
    } else {
        let MutVal::Arr(elements) = parent else {
            return false;
        };
        let Some(position) = array_position(elements.len(), element) else {
            return false;
        };
        let exists = position < elements.len();
        match (kind, exists) {
            (ModifyType::Set | ModifyType::Replace, true) => elements[position] = new_val.clone(),
            (ModifyType::Set | ModifyType::Insert, false) => elements.push(new_val.clone()),
            (ModifyType::Remove, true) => {
                elements.remove(position);
            }
            _ => return false,
        }
        true
    }
}

fn parent_has_key(pairs: &[(Vec<u8>, MutVal)], key: &[u8]) -> bool {
    pairs.iter().any(|(existing, _)| existing.as_slice() == key)
}

/// `ResolveParent` and `ApplyModify` below `value`: walks to the parent of the last
/// element, creating missing containers (SQLite-style, by the type of the next element)
/// when `create` is set; created containers are attached only if the modification
/// succeeds.
fn modify_elements(
    value: &mut MutVal,
    elements: &[PathElement],
    kind: ModifyType,
    new_val: &MutVal,
    create: bool,
) -> bool {
    roastedduck_common::stack::grow(|| {
        let [element, rest @ ..] = elements else {
            return false;
        };
        if rest.is_empty() {
            return apply_modify(value, element, kind, new_val);
        }
        let child_position = match (&*value, element) {
            (MutVal::Obj(pairs), PathElement::Key(key)) => {
                pairs.iter().position(|(existing, _)| existing.as_slice() == key.as_slice())
            }
            (MutVal::Obj(_), _) | (_, PathElement::Key(_)) => return false,
            (MutVal::Arr(items), _) => {
                let Some(position) = array_position(items.len(), element) else {
                    return false;
                };
                (position < items.len()).then_some(position)
            }
            _ => return false,
        };
        if let Some(position) = child_position {
            let child = match value {
                MutVal::Obj(pairs) => &mut pairs[position].1,
                MutVal::Arr(items) => &mut items[position],
                _ => return false,
            };
            return modify_elements(child, rest, kind, new_val, create);
        }
        if !create {
            return false;
        }
        let mut created = if matches!(rest[0], PathElement::Key(_)) {
            MutVal::Obj(Vec::new())
        } else {
            MutVal::Arr(Vec::new())
        };
        if !modify_elements(&mut created, rest, kind, new_val, create) {
            return false;
        }
        attach_child(value, element, created);
        true
    })
}

/// `ModifyDocumentElements`: the empty path modifies the root.
fn modify_document_elements(
    root: &mut Option<MutVal>,
    elements: &[PathElement],
    new_val: Option<MutVal>,
    kind: ModifyType,
) {
    if elements.is_empty() {
        // `ModifyRoot`: the root always exists, so INSERT never applies.
        match kind {
            ModifyType::Set | ModifyType::Replace => *root = new_val,
            ModifyType::Insert => {}
            ModifyType::Remove => *root = None,
        }
        return;
    }
    let create = matches!(kind, ModifyType::Set | ModifyType::Insert);
    if let Some(value) = root {
        let new_val = new_val.unwrap_or(MutVal::Null);
        modify_elements(value, elements, kind, &new_val, create);
    }
}

/// `ModifyAtPointer`: SET tries a set and falls back to an add (e.g. `/-` appends),
/// INSERT adds only where nothing is yet.
fn modify_at_pointer(root: &mut MutVal, pointer: &[u8], new_val: Option<MutVal>, kind: ModifyType) {
    match (kind, new_val) {
        (ModifyType::Set, Some(new_val)) => {
            if !mut_ptr_put(root, pointer, new_val.clone(), true, false) {
                mut_ptr_put(root, pointer, new_val, true, true);
            }
        }
        (ModifyType::Insert, Some(new_val)) => {
            if mut_ptr_get(root, pointer).is_none() {
                mut_ptr_put(root, pointer, new_val, true, true);
            }
        }
        (ModifyType::Replace, Some(new_val)) => {
            mut_ptr_replace(root, pointer, new_val);
        }
        (ModifyType::Remove, _) => {
            mut_ptr_remove(root, pointer);
        }
        _ => {}
    }
}

/// `ModifyDocument`: by the bind data's parsed path, a constant pointer, or the row's path.
fn modify_document(
    root: &mut Option<MutVal>,
    info: &ModifyBindData,
    path: &[u8],
    new_val: Option<MutVal>,
    kind: ModifyType,
) -> Result<()> {
    if let Some(elements) = &info.elements {
        modify_document_elements(root, elements, new_val, kind);
        return Ok(());
    }
    let pointer = if info.constant { info.path.as_slice() } else { path };
    if pointer.first() == Some(&b'/') {
        if let Some(value) = root {
            modify_at_pointer(value, pointer, new_val, kind);
        }
        return Ok(());
    }
    // A non-constant path, or a constant one that did not parse at bind time.
    let elements = parse_modify_path(path, false)?;
    modify_document_elements(root, &elements, new_val, kind);
    Ok(())
}

/// `ModifyFunction` and `JsonRemoveFunction`: NULL if any argument is NULL, and for
/// `json_remove` if the root was removed.
fn modify_rows(kind: ModifyType, args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let info = state
        .bind_data
        .as_ref()
        .and_then(|data| data.as_any().downcast_ref::<ModifyBindData>())
        .ok_or_else(|| Error::internal("JSON modification function without its bind data"))?;
    let info = ModifyBindData {
        constant: info.constant,
        path: info.path.clone(),
        elements: info.elements.clone(),
    };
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
    for row in 0..rows {
        let values: Vec<Option<&[u8]>> = inputs.iter().map(|input| input.get(row)).collect();
        if values.iter().any(Option::is_none) {
            builder.push_null();
            continue;
        }
        let (Some(json), Some(path)) = (values[0], values[1]) else {
            builder.push_null();
            continue;
        };
        arena.reset();
        let doc = read_document(arena, json)?;
        let mut root = Some(MutVal::from_doc(&arena.doc(), doc.root));
        let new_val = match values.get(2).copied().flatten() {
            Some(value) => {
                let value_doc = read_document(arena, value)?;
                Some(MutVal::from_doc(&arena.doc(), value_doc.root))
            }
            None => None,
        };
        modify_document(&mut root, &info, path, new_val, kind)?;
        match root {
            Some(root) => builder.push_with(|buf| root.write(buf)),
            None => builder.push_null(),
        }
    }
    *result = builder.finish(&json_type())?;
    if constant {
        result.make_constant();
    }
    Ok(())
}

fn modify_function(name: &'static str, kind: ModifyType) -> ScalarFunctionSet {
    let mut arguments = vec![json_type(), LogicalType::VARCHAR];
    if kind != ModifyType::Remove {
        arguments.push(json_type());
    }
    let mut function = ScalarFunction::new(
        name,
        arguments,
        json_type(),
        move |args: &DataChunk, state: &mut FunctionState, result: &mut Vector| {
            modify_rows(kind, args, state, result)
        },
    )
    .with_bind(bind_modify);
    // Throws for invalid JSON paths.
    function.set_fallible();
    let mut set = ScalarFunctionSet::new(name);
    set.add(function);
    set
}

/// `JSONFunctions::GetInsertFunction`.
pub(crate) fn insert_function() -> ScalarFunctionSet {
    modify_function("json_insert", ModifyType::Insert)
}

/// `JSONFunctions::GetRemoveFunction`.
pub(crate) fn remove_function() -> ScalarFunctionSet {
    modify_function("json_remove", ModifyType::Remove)
}

/// `JSONFunctions::GetReplaceFunction`.
pub(crate) fn replace_function() -> ScalarFunctionSet {
    modify_function("json_replace", ModifyType::Replace)
}

/// `JSONFunctions::GetSetFunction`.
pub(crate) fn set_function() -> ScalarFunctionSet {
    modify_function("json_set", ModifyType::Set)
}
