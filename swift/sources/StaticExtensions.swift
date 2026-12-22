/// Registers the extensions built into the package, which `Database` asks for before it opens the first database.
///
/// DuckDB's package generates this function in C, because its extensions are separate static libraries. The library
/// of this package already knows every extension it contains, so there is nothing left to register.
func duckdb_register_static_extensions() -> Int32 { 0 }
