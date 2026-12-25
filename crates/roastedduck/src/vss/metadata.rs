//! The settings, the pragma's signature and the columns of `pragma_hnsw_index_info`.

use roastedduck_common::ByteString;
use roastedduck_function::{ExtensionOption, PragmaFunction, PragmaFunctionSet};
use roastedduck_types::{LogicalType, Value};

/// VSS settings, with the pinned defaults, descriptions, and default SESSION scope.
pub(crate) fn options() -> [ExtensionOption; 3] {
    [
        ExtensionOption::new(
            "hnsw_enable_experimental_persistence",
            "experimental: enable creating HNSW indexes in persistent databases",
            LogicalType::BOOLEAN,
            Value::boolean(false),
        ),
        ExtensionOption::new(
            "hnsw_ef_search",
            "experimental: override the ef_search parameter when scanning HNSW indexes",
            LogicalType::BIGINT,
            // Upstream AddExtensionOption uses its default Value(), a SQL NULL.
            Value::null(LogicalType::SQLNULL),
        ),
        ExtensionOption::new(
            "hnsw_prefilter",
            "experimental: apply static table filters before searching HNSW indexes",
            LogicalType::BOOLEAN,
            Value::boolean(true),
        ),
    ]
}

/// Signature only: the runtime must supply actual index lookup and compaction.
pub(crate) fn compact_pragma() -> PragmaFunctionSet {
    PragmaFunctionSet::single(PragmaFunction::call(
        "hnsw_compact_index",
        vec![LogicalType::VARCHAR],
    ))
}

/// What `pragma_hnsw_index_info` reports of a level of the graph.
pub(super) fn level_type() -> LogicalType {
    LogicalType::struct_type(
        ["nodes", "edges", "max_edges", "allocated_bytes"]
            .into_iter()
            .map(|name| (name.into(), LogicalType::BIGINT))
            .collect(),
    )
}

/// Output schema of `pragma_hnsw_index_info()`, in the pinned column order.
pub(crate) fn index_info_schema() -> (Vec<ByteString>, Vec<LogicalType>) {
    let columns = [
        ("catalog_name", LogicalType::VARCHAR),
        ("schema_name", LogicalType::VARCHAR),
        ("index_name", LogicalType::VARCHAR),
        ("table_name", LogicalType::VARCHAR),
        ("metric", LogicalType::VARCHAR),
        ("dimensions", LogicalType::BIGINT),
        ("count", LogicalType::BIGINT),
        ("capacity", LogicalType::BIGINT),
        ("approx_memory_usage", LogicalType::BIGINT),
        ("levels", LogicalType::BIGINT),
        ("levels_stats", LogicalType::list(level_type())),
    ];
    columns.into_iter().map(|(name, ty)| (name.into(), ty)).unzip()
}
