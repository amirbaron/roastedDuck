//! VARIANT functions (DuckDB's `function/scalar/variant`): `variant_extract`,
//! `variant_typeof` and `variant_normalize`.

use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_function::{BindInput, FunctionData, NullHandling, ScalarFunction, ScalarFunctionSet};
use roastedduck_types::variant::{VariantData, VariantLogicalType, VariantPathComponent};
use roastedduck_types::{LogicalType, LogicalTypeId, Value, Vector};

/// The path step of a `variant_extract` call (DuckDB's `VariantExtractBindData`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExtractPath(VariantPathComponent);

impl FunctionData for ExtractPath {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Applies `kernel` to every row of a VARIANT column, producing a vector of `ty`; NULL
/// rows stay NULL unless `kernel` handles them.
fn map_rows(
    input: &Vector,
    count: usize,
    ty: &LogicalType,
    mut kernel: impl FnMut(Option<VariantData>) -> Result<Option<Value>>,
) -> Result<Vector> {
    let rows = if input.is_constant() { count.min(1) } else { count };
    let mut out = Vector::flat(ty.clone(), rows.max(1));
    for row in 0..rows {
        match kernel(VariantData::from_vector(input, row)?)? {
            Some(value) if !value.is_null() => out.set_value(row, &value)?,
            _ => out.set_null(row),
        }
    }
    if input.is_constant() {
        let value = out.get_value(0);
        return if value.is_null() {
            Ok(Vector::constant_null(ty.clone()))
        } else {
            Vector::constant(&value)
        };
    }
    Ok(out)
}

/// `VariantExtractBind`: the path must be a constant VARCHAR (field) or integer of any type
/// (1-based index; 2.0.1 accepts every integral type, so `variant_extract(v, 1)` binds).
fn bind_extract(_: &mut ScalarFunction, input: &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> {
    if input.argument_types.len() != 2 {
        return Err(Error::binder(
            "'variant_extract' expects two arguments, VARIANT column and VARCHAR path",
        ));
    }
    let path_type = &input.argument_types[1];
    if path_type.id() != LogicalTypeId::Varchar && !path_type.is_integral() {
        return Err(Error::binder(format!(
            "'variant_extract' expects the second argument to be of type VARCHAR or any integer type, not {path_type}"
        )));
    }
    let Some(constant) = input.constant_argument(1)?.filter(|value| !value.is_null()) else {
        return Err(Error::binder(
            "'variant_extract' expects the second argument to be a constant expression",
        ));
    };
    let component = if path_type.id() == LogicalTypeId::Varchar {
        VariantPathComponent::Key(constant.to_varchar_bytes()?)
    } else {
        // `GetValue<uint32_t>`: the overload casts the index to UINTEGER, so it fits.
        let index = constant
            .as_i128()
            .and_then(|index| u32::try_from(index).ok())
            .ok_or_else(|| {
                Error::conversion(format!(
                    "Type {path_type} with value {} can't be cast to UINTEGER",
                    constant.to_varchar().unwrap_or_default()
                ))
            })?;
        if index == 0 {
            return Err(Error::binder(
                "Extracting index 0 from VARIANT(ARRAY) is invalid, indexes are 1-based",
            ));
        }
        VariantPathComponent::Index(index - 1)
    };
    Ok(Some(Arc::new(ExtractPath(component))))
}

fn extract_overload(path: LogicalType) -> ScalarFunction {
    ScalarFunction::new(
        "variant_extract",
        vec![LogicalType::variant(), path],
        LogicalType::variant(),
        |args, state, result| {
            let path = state
                .bind_data
                .as_ref()
                .and_then(|data| data.as_any().downcast_ref::<ExtractPath>())
                .ok_or_else(|| Error::internal("variant_extract without bind data"))?;
            *result = roastedduck_types::variant_vector::extract(
                args.column(0),
                std::slice::from_ref(&path.0),
                args.len(),
            )?;
            Ok(())
        },
    )
    .with_bind(bind_extract)
}

/// `variant_extract(variant, field)` and `variant_extract(variant, index)`.
pub fn variant_extract_functions() -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new("variant_extract");
    set.add(extract_overload(LogicalType::VARCHAR));
    set.add(extract_overload(LogicalType::UINTEGER));
    set
}

/// `variant_typeof(variant)`: the type of the root value; NULL rows are `VARIANT_NULL`.
pub fn variant_typeof_functions() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "variant_typeof",
        vec![LogicalType::variant()],
        LogicalType::VARCHAR,
        |args, _, result| {
            let input = args.column(0);
            let rows = if input.is_constant() { args.len().min(1) } else { args.len() };
            let mut out = Vector::flat(LogicalType::VARCHAR, rows.max(1));
            let mut name = Vec::new();
            for row in 0..rows {
                name.clear();
                match VariantData::from_vector(input, row)? {
                    Some(data) => data.write_type_name(0, &mut name)?,
                    None => name.extend_from_slice(VariantLogicalType::VariantNull.name().as_bytes()),
                }
                // The C++ kernel adds type_str.c_str() to its VARCHAR vector.
                let text = name.split(|byte| *byte == 0).next().unwrap_or_default();
                let string = out.add_string(text);
                out.values_mut::<roastedduck_types::StringT>()[row] = string;
            }
            if input.is_constant() {
                out.make_constant();
            }
            *result = out;
            Ok(())
        },
    );
    function.null_handling = NullHandling::Special;
    let mut set = ScalarFunctionSet::new("variant_typeof");
    set.add(function);
    set
}

/// `variant_normalize(variant)`: the canonical representation (fields sorted by key),
/// used as the collation of VARIANT.
pub fn variant_normalize_functions() -> ScalarFunctionSet {
    let function = ScalarFunction::new(
        "variant_normalize",
        vec![LogicalType::variant()],
        LogicalType::variant(),
        |args, _, result| {
            let ty = result.logical_type().clone();
            *result = map_rows(args.column(0), args.len(), &ty, |data| {
                data.map(|data| Ok(data.normalize()?.to_value())).transpose()
            })?;
            Ok(())
        },
    );
    let mut set = ScalarFunctionSet::new("variant_normalize");
    set.add(function);
    set
}

/// Every VARIANT function (`variant_extract_string` is registered by the JSON crate, which
/// renders values as JSON).
pub fn variant_functions() -> Vec<ScalarFunctionSet> {
    vec![
        variant_extract_functions(),
        variant_typeof_functions(),
        variant_normalize_functions(),
        super::variant_comparator::variant_comparator_functions(),
        super::variant_comparator::variant_contains_functions(),
        super::variant_path::variant_type_functions(),
        super::variant_path::variant_keys_functions(),
        super::variant_path::variant_array_length_functions(),
        super::variant_path::variant_exists_functions(),
    ]
}
