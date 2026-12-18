//! Real typed extension entries must bind to their implementations, including lazy ICU.
use roastedduck::{Config, Database, Result, Value};

#[test]
fn typed_placeholders_are_replaced_by_real_core_and_icu_implementations() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    let result = connection.query(
        "SELECT year(DATE '2024-04-05'), year(TIMESTAMPTZ '2024-04-05 00:00:00+00'),
         date_part(['year','month'], DATE '2024-04-05').month,
         len(range(TIMESTAMP '2024-01-01', TIMESTAMP '2024-01-04', INTERVAL '1 day')),
         len(generate_series(TIMESTAMPTZ '2024-01-01 00:00:00+00',
                             TIMESTAMPTZ '2024-01-04 00:00:00+00', INTERVAL '1 day'))",
    )?;
    for (index, value) in [2024, 2024, 4, 3, 4].into_iter().enumerate() {
        assert_eq!(result.value(index, 0), Value::bigint(value));
    }
    assert_eq!(
        connection
            .query("SELECT count(*) FROM duckdb_functions()")?
            .value(0, 0),
        // roastedDuck's own count, pinned so that a change of the function catalog is seen:
        // it is not C++'s. C++ 2.0.1's library reports 3,338: it also loads demo_capi, and
        // has the 2.0.1 functions roastedDuck has not ported yet (M4). Since the 2.0 port,
        // the autocomplete extension added duckdb_format_sql (two overloads); 2.0.1 dropped
        // the verify_external / verify_serializer / verify_fetch_row pragmas (with their
        // disable_ forms) and all_profiling_output, and added duckdb_available_metrics. M3
        // added duckdb_triggers, M3 part 2 __internal_barrier (secure views), M3 part 3 the
        // seven external resource functions (register_external_resource_type,
        // duckdb_external_resource_types, create/destroy/register/deregister_external_resource,
        // duckdb_external_resources) and duckdb_extension_repositories. M4 part 1 added 69
        // rows: 2.0.1's new functions (lttb, setval, comparison functions, json_set & co,
        // round_even, fmod, vertex_extract, duckdb_dialects, ...) and new overloads. M4 part 2
        // added 109: the TIMESTAMPTZ_NS overloads, the variant_* functions,
        // variant_comparator, variant_group_object/array and bitstring_byte_comparable. M5
        // part 2 added parquet_page_index (two overloads).
        Value::bigint(3139)
    );
    Ok(())
}

#[test]
fn an_icu_placeholder_loads_and_delegates_before_executing_its_kernel() -> Result<()> {
    let config = Config {
        load_extensions: false,
        ..Config::default()
    };
    let mut connection = Database::open("", &config)?.connect()?;
    assert_eq!(
        connection
            .query("SELECT loaded FROM duckdb_extensions() WHERE extension_name='icu'")?
            .value(0, 0),
        Value::boolean(false)
    );
    assert_eq!(
        connection
            .query("SELECT year(TIMESTAMPTZ '2024-04-05 00:00:00+00')")?
            .value(0, 0),
        Value::bigint(2024)
    );
    assert_eq!(
        connection
            .query("SELECT loaded FROM duckdb_extensions() WHERE extension_name='icu'")?
            .value(0, 0),
        Value::boolean(true)
    );
    connection.query("SET TimeZone='Asia/Jerusalem'")?;
    assert_eq!(
        connection
            .query("SELECT hour(TIMESTAMPTZ '2024-04-05 00:00:00+00')")?
            .value(0, 0),
        Value::bigint(3)
    );
    Ok(())
}

/// Every fresh database gives its main database the same oid: roastedDuck's own value,
/// pinned so that a change of the catalog's builtin entries is seen. It is not C++'s: the
/// oid follows two catalog oids per builtin function entry, and C++ 2.0.1's library, with
/// more functions (see above), reports 20,746.
#[test]
fn independently_initialized_main_identities_are_the_same() -> Result<()> {
    for _ in 0..3 {
        let mut connection = Database::open_in_memory()?.connect()?;
        assert_eq!(
            connection
                .query("SELECT database_oid FROM duckdb_databases() WHERE database_name='memory'")?
                .value(0, 0),
            // 2.0.1's pragma and table function changes (see above) took 12 off;
            // duckdb_triggers added 2, __internal_barrier 2, M3 part 3's eight functions 16,
            // M4 part 1's 21 new function entries 42, M4 part 2's (variant_* functions,
            // variant_comparator, bitstring_byte_comparable) 14.
            Value::bigint(20688)
        );
    }
    Ok(())
}
