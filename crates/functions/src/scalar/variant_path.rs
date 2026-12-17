//! The VARIANT path functions of DuckDB 2.0.1 (`function/scalar/variant/variant_path_function.cpp`,
//! `variant_path_function.hpp`, `variant_bind_utils.cpp`): `variant_type`, `variant_keys`,
//! `variant_array_length` and `variant_exists` (and `variant_extract_string`, which the JSON crate
//! builds on [`path_function_set`]).
//!
//! Each takes a VARIANT and optionally a constant path (a VARCHAR key, the empty string for the
//! root) or a list of paths, and writes one result per path.

use std::sync::Arc;

use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::{BindInput, FunctionData, ScalarFunction, ScalarFunctionSet};
use roastedduck_types::variant::{VariantData, VariantLogicalType};
use roastedduck_types::{LogicalType, LogicalTypeId, Value, Vector};

/// A resolved path: the VARIANT and the index of the value the path leads to.
pub type PathNode<'a> = Option<(&'a VariantData, u32)>;

/// Writes the result of one path for one row (the `write_fn` of `VariantPathFunction::Execute`).
pub type PathWriter = Arc<dyn Fn(PathNode<'_>) -> Result<Value> + Send + Sync>;

/// `VariantPathBindData`: the paths, each a list of keys (a path is a single key; the empty
/// string is the root), and whether the result is a list.
#[derive(Debug, Clone, PartialEq, Eq)]
struct VariantPathBindData {
    paths: Vec<Vec<ByteString>>,
    list: bool,
}

impl FunctionData for VariantPathBindData {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn equals(&self, other: &dyn FunctionData) -> bool {
        other.as_any().downcast_ref::<Self>().is_some_and(|other| other == self)
    }
}

/// One path of the bind data (`VariantPathBindData(const string &)`).
fn path_of(text: ByteString) -> Vec<ByteString> {
    if text.is_empty() { Vec::new() } else { vec![text] }
}

/// `VariantBindUtils::VariantPathBind`.
fn bind_path(function: &mut ScalarFunction, input: &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> {
    let name = String::from_utf8_lossy(function.name.as_ref()).into_owned();
    if input.argument_types.len() == 1 {
        // No path supplied, execute the function over the root of the variant.
        return Ok(Some(Arc::new(VariantPathBindData {
            paths: vec![Vec::new()],
            list: false,
        })));
    }
    if input.argument_types.len() != 2 {
        return Err(Error::binder(format!(
            "{name} expects either one VARIANT column argument, or two VARIANT column and VARCHAR path arguments"
        )));
    }
    let path_type = &input.argument_types[1];
    let invalid = || {
        Error::binder(format!(
            "{name} expects the second argument to be of type VARCHAR or VARCHAR[], not {path_type}"
        ))
    };
    match path_type.id() {
        LogicalTypeId::Varchar => {}
        LogicalTypeId::List => {
            let child = path_type.child_type().map(LogicalType::id);
            if !matches!(child, Some(LogicalTypeId::Varchar | LogicalTypeId::SqlNull)) {
                return Err(invalid());
            }
        }
        _ => return Err(invalid()),
    }
    let constant = crate::constant_argument(input, 1, "path", &name, false)?;
    let bind = match constant.logical_type().id() {
        LogicalTypeId::Varchar => VariantPathBindData {
            paths: vec![path_of(constant.to_varchar_bytes()?)],
            list: false,
        },
        LogicalTypeId::List => {
            let mut paths = Vec::new();
            for child in constant.children().unwrap_or_default() {
                if child.is_null() {
                    return Err(Error::binder(format!("'{name}' does not accept NULL paths")));
                }
                paths.push(path_of(child.to_varchar_bytes()?));
            }
            VariantPathBindData { paths, list: true }
        }
        _ => {
            return Err(Error::binder(format!(
                "{name} received an unexpected type for the second argument"
            )));
        }
    };
    Ok(Some(Arc::new(bind)))
}

/// `VariantPathFunction::ResolvePath`: walks the keys of `path` through OBJECTs (the first child
/// of a key wins); `None` when the path is missing.
fn resolve_path<'a>(data: &'a VariantData, path: &[ByteString]) -> Result<PathNode<'a>> {
    let mut index = 0;
    for key in path {
        if data.type_id(index)? != VariantLogicalType::Object {
            return Ok(None);
        }
        let nested = data.nested(index)?;
        let mut found = None;
        for child in 0..nested.child_count {
            let child = data.child(nested, child)?;
            if data.child_key(child)? == key {
                found = Some(child.values_index);
                break;
            }
        }
        match found {
            Some(child) => index = child,
            None => return Ok(None),
        }
    }
    Ok(Some((data, index)))
}

/// `VariantPathFunction::Execute`: one result (or a list of one result per path) per row.
fn execute(
    input: &Vector,
    count: usize,
    bind: &VariantPathBindData,
    result_type: &LogicalType,
    write: &PathWriter,
) -> Result<Vector> {
    let rows = if input.is_constant() { count.min(1) } else { count };
    let mut out = Vector::flat(result_type.clone(), rows.max(1));
    for row in 0..rows {
        let Some(data) = VariantData::from_value(&input.get_value(row))? else {
            out.set_null(row);
            continue;
        };
        let value = if bind.list {
            let element_type = result_type.child_type().cloned().unwrap_or(LogicalType::SQLNULL);
            let items = bind
                .paths
                .iter()
                .map(|path| write(resolve_path(&data, path)?))
                .collect::<Result<Vec<_>>>()?;
            Value::list(element_type, items)
        } else {
            write(resolve_path(&data, &bind.paths[0])?)?
        };
        if value.is_null() {
            out.set_null(row);
        } else {
            out.set_value(row, &value)?;
        }
    }
    if input.is_constant() {
        out.make_constant();
    }
    Ok(out)
}

/// `VariantPathFunction::CreateFunctionSet`: `f(VARIANT)` (when the path is optional),
/// `f(VARIANT, VARCHAR)` and `f(VARIANT, VARCHAR[]) -> LIST(return_type)`.
pub fn path_function_set(
    name: &str,
    return_type: LogicalType,
    path_optional: bool,
    write: PathWriter,
) -> ScalarFunctionSet {
    let kernel = |write: PathWriter| {
        move |args: &roastedduck_types::DataChunk,
              state: &mut roastedduck_function::FunctionState,
              result: &mut Vector| {
            let bind = state
                .bind_data
                .as_ref()
                .and_then(|data| data.as_any().downcast_ref::<VariantPathBindData>())
                .ok_or_else(|| Error::internal("variant path function without bind data"))?;
            let ty = result.logical_type().clone();
            *result = execute(args.column(0), args.len(), bind, &ty, &write)?;
            Ok(())
        }
    };
    let mut set = ScalarFunctionSet::new(name);
    if path_optional {
        set.add(
            ScalarFunction::new(
                name,
                vec![LogicalType::variant()],
                return_type.clone(),
                kernel(Arc::clone(&write)),
            )
            .with_bind(bind_path),
        );
    }
    set.add(
        ScalarFunction::new(
            name,
            vec![LogicalType::variant(), LogicalType::VARCHAR],
            return_type.clone(),
            kernel(Arc::clone(&write)),
        )
        .with_bind(bind_path),
    );
    set.add(
        ScalarFunction::new(
            name,
            vec![LogicalType::variant(), LogicalType::list(LogicalType::VARCHAR)],
            LogicalType::list(return_type),
            kernel(write),
        )
        .with_bind(bind_path),
    );
    set
}

/// `variant_type`: the type of the value at the path (`WriteTypeResult`), NULL if missing.
pub fn variant_type_functions() -> ScalarFunctionSet {
    path_function_set(
        "variant_type",
        LogicalType::VARCHAR,
        true,
        Arc::new(|node| {
            Ok(match node {
                Some((data, index)) => Value::varchar(data.type_id(index)?.name()),
                None => Value::null(LogicalType::VARCHAR),
            })
        }),
    )
}

/// `variant_keys`: the keys of an OBJECT in sorted order, `[]` for other values
/// (`WriteKeysResult`).
pub fn variant_keys_functions() -> ScalarFunctionSet {
    path_function_set(
        "variant_keys",
        LogicalType::list(LogicalType::VARCHAR),
        true,
        Arc::new(|node| {
            let Some((data, index)) = node else {
                return Ok(Value::null(LogicalType::list(LogicalType::VARCHAR)));
            };
            let mut keys = Vec::new();
            if data.type_id(index)? == VariantLogicalType::Object {
                for child in data.sorted_object_children(data.nested(index)?)? {
                    keys.push(Value::bytes(LogicalType::VARCHAR, data.child_key(child)?.as_bytes()));
                }
            }
            Ok(Value::list(LogicalType::VARCHAR, keys))
        }),
    )
}

/// `variant_array_length`: the length of an ARRAY, 0 for other values
/// (`WriteArrayLengthsResult`).
pub fn variant_array_length_functions() -> ScalarFunctionSet {
    path_function_set(
        "variant_array_length",
        LogicalType::UBIGINT,
        true,
        Arc::new(|node| {
            let Some((data, index)) = node else {
                return Ok(Value::null(LogicalType::UBIGINT));
            };
            let length = if data.type_id(index)? == VariantLogicalType::Array {
                data.nested(index)?.child_count
            } else {
                0
            };
            Ok(Value::ubigint(u64::from(length)))
        }),
    )
}

/// `variant_exists`: whether the path exists (`WriteExistsResult`); the path is required.
pub fn variant_exists_functions() -> ScalarFunctionSet {
    path_function_set(
        "variant_exists",
        LogicalType::BOOLEAN,
        false,
        Arc::new(|node| Ok(Value::boolean(node.is_some()))),
    )
}
