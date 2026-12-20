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
        // The refreshed registry took the count to 3,157. The invoke and
        // index_key scalar functions each add one callable signature.
        // Since 9136b66c the two geometry helpers, two internal JSON copy
        // functions and three GeoJSON signatures add seven. Twelve more
        // overloads accept structured file inputs, three readers handle
        // individual files, and duckdb_secret_type_parameters adds one.
        // Default sample sizes remove 16 duplicate reservoir_quantile signatures.
        Value::bigint(3166)
    );
    // Pin the additions by group as well as the total, so replacing a
    // missing signature with an unrelated one cannot satisfy both.
    let inventory = connection.query(
        "SELECT
            count(*) FILTER (WHERE function_name IN (
                '__internal_compress_geometry_point', '__internal_decompress_geometry_point',
                '__internal_json_copy_to_geojson', '__internal_json_copy_to_json',
                'st_asgeojson', 'st_geomfromgeojson')),
            count(*) FILTER (WHERE function_name IN (
                'glob', 'parquet_scan', 'read_csv', 'read_csv_auto', 'read_json', 'read_json_auto',
                'read_json_objects', 'read_json_objects_auto', 'read_ndjson', 'read_ndjson_auto',
                'read_ndjson_objects', 'read_parquet')),
            count(*) FILTER (WHERE function_name IN (
                'read_single_csv_file', 'read_single_json_file', 'read_single_parquet_file')),
            count(*) FILTER (WHERE function_name = 'duckdb_secret_type_parameters')
         FROM duckdb_functions()",
    )?;
    for (index, count) in [7, 36, 3, 1].into_iter().enumerate() {
        assert_eq!(inventory.value(index, 0), Value::bigint(count));
    }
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
            // The regenerated inventory adds six. Registering invoke as
            // a builtin adds two more before the main database opens.
            // The signed build at 191b850d had reached 20,702.
            // duckdb_secret_type_parameters adds one builtin entry.
            Value::bigint(20704)
        );
    }
    Ok(())
}

#[test]
fn temporal_overloads_work_with_lazy_and_eager_registration() -> Result<()> {
    for load_extensions in [false, true] {
        let config = Config { load_extensions, ..Config::default() };
        let mut connection = Database::open("", &config)?.connect()?;
        let result = connection.query(
            "SELECT date_part(['hour'], TIMESTAMP_NS '2001-02-03 04:05:06.125').hour,
                    datepart(['hour'], TIMESTAMP_NS '2001-02-03 04:05:06.125').hour,
                    timezone(TIMETZ '04:05:06-04:30'), timezone_hour(TIMETZ '04:05:06-04:30'),
                    timezone_minute(TIMETZ '04:05:06-04:30'),
                    timezone(TIME_NS '03:04:05'), timezone_hour(TIMESTAMP_NS '2001-02-03')",
        )?;
        for (column, value) in [4, 4, -16_200, -4, -30, 0, 0].into_iter().enumerate() {
            assert_eq!(result.value(column, 0), Value::bigint(value));
        }
        let result = connection.query(
            "SELECT time_bucket(INTERVAL '1 hour', TIME '04:11:00'),
                    time_bucket(INTERVAL '1 hour', TIME '04:11:00', INTERVAL '30 minutes'),
                    time_bucket(INTERVAL '1 hour', TIME '04:11:00', TIME '00:15:00')",
        )?;
        for (column, value) in ["04:00:00", "03:30:00", "03:15:00"].into_iter().enumerate() {
            assert_eq!(result.value(column, 0).to_varchar()?, value);
        }
    }
    Ok(())
}
