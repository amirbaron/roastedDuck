//! The scalar functions between VARIANT and its Parquet encoding.

use roastedduck_function::{NullHandling, ScalarFunction, ScalarFunctionSet};
use roastedduck_types::{LogicalType, parquet_variant};

/// `GetParquetVariantType`: the Parquet layout of an unshredded VARIANT.
pub fn parquet_variant_type() -> LogicalType {
    parquet_variant::storage_type().with_alias("PARQUET_VARIANT")
}

/// `variant_to_parquet_variant(VARIANT)` and `variant_bytes_to_variant(BLOB)`.
pub fn functions() -> Vec<ScalarFunctionSet> {
    let mut to_parquet = ScalarFunctionSet::new("variant_to_parquet_variant");
    let mut function = ScalarFunction::new(
        "variant_to_parquet_variant",
        vec![LogicalType::variant()],
        LogicalType::ANY,
        |args, _, result| {
            let encoded = parquet_variant::encode_vector(args.column(0), args.len())?;
            *result = encoded.reinterpret(parquet_variant_type())?;
            Ok(())
        },
    );
    function = function.with_bind(|function, _| {
        function.return_type = parquet_variant_type();
        Ok(None)
    });
    function.null_handling = NullHandling::Special;
    to_parquet.add(function.fallible());

    let mut from_bytes = ScalarFunctionSet::new("variant_bytes_to_variant");
    let mut function = ScalarFunction::new(
        "variant_bytes_to_variant",
        vec![LogicalType::BLOB],
        LogicalType::variant(),
        |args, _, result| {
            *result = parquet_variant::decode_vector(args.column(0), args.len())?;
            Ok(())
        },
    );
    function.null_handling = NullHandling::Special;
    from_bytes.add(function);
    vec![to_parquet.fallible(), from_bytes.fallible()]
}
