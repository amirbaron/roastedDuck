//! VARIANT functions (DuckDB's `function/scalar/variant`): `variant_extract`,
//! `variant_typeof` and `variant_normalize`.

use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_function::{BindInput, FunctionData, NullHandling, ScalarFunction, ScalarFunctionSet};
use roastedduck_types::variant::{VariantAccess, VariantLogicalType, VariantPathComponent};
use roastedduck_types::variant_normalizer::VariantNormalizer;
use roastedduck_types::variant_vector::VariantVectorView;
use roastedduck_types::{LogicalType, LogicalTypeId, StringVectorBuilder};

/// The path step of a `variant_extract` call (DuckDB's `VariantExtractBindData`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExtractPath(VariantPathComponent);

impl FunctionData for ExtractPath {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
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
    let parameter = if path_type.id() == LogicalTypeId::Varchar {
        "field"
    } else {
        "index"
    };
    let constant = crate::constant_argument(input, 1, parameter, "variant_extract", false)?;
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
            let view = VariantVectorView::new(input)?;
            let mut names = StringVectorBuilder::default();
            for row in 0..rows {
                let start = names.buffer().len();
                match view.row(row) {
                    Some(variant) => variant.write_type_name(0, names.buffer())?,
                    None => names
                        .buffer()
                        .extend_from_slice(VariantLogicalType::VariantNull.name().as_bytes()),
                }
                // The C++ kernel adds type_str.c_str() to its VARCHAR vector.
                if let Some(end) = names.buffer()[start..].iter().position(|&byte| byte == 0) {
                    names.buffer().truncate(start + end);
                }
                names.finish_row();
            }
            let mut out = names.finish(LogicalType::VARCHAR);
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
            let input = args.column(0);
            let rows = if input.is_constant() { args.len().min(1) } else { args.len() };
            let view = VariantVectorView::new(input)?;
            let mut out = VariantNormalizer::with_capacity(rows);
            for row in 0..rows {
                match view.row(row) {
                    Some(variant) => {
                        out.start_row();
                        out.visit(&variant, 0)?;
                    }
                    None => out.push_null(),
                }
            }
            *result = out.finish(&LogicalType::variant());
            if input.is_constant() {
                result.make_constant();
            }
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
