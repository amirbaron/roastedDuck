//! Startup secret isolation and the progress-time setting's client-visible side effects.
use roastedduck::{Config, Database, ErrorKind, Result, Value};

#[test]
fn parquet_extension_options_are_session_scoped_typed_and_registered_on_load() -> Result<()> {
    let database = Database::open_in_memory()?;
    let mut first = database.connect()?;
    let second = database.connect()?;
    first.query("SET binary_as_string=true")?;
    assert_eq!(first.current_setting("binary_as_string")?, Value::boolean(true));
    assert_eq!(second.current_setting("binary_as_string")?, Value::boolean(false));
    assert_eq!(
        first
            .query("SELECT scope FROM duckdb_settings() WHERE name='binary_as_string'")?
            .value(0, 0),
        Value::varchar("LOCAL")
    );
    let error = first
        .query("SET binary_as_string='not-bool'")
        .expect_err("a failed cast must preserve the current session value");
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
    assert_eq!(first.current_setting("binary_as_string")?, Value::boolean(true));
    first.query("SET binary_as_string=NULL")?;
    assert!(first.current_setting("binary_as_string")?.is_null());
    assert!(
        first
            .query("SELECT value FROM duckdb_settings() WHERE name='binary_as_string'")?
            .value(0, 0)
            .is_null()
    );
    let mut config = Config::default();
    config.set_option_by_name("binary_as_string", Value::boolean(true))?;
    let connection = Database::open("", &config)?.connect()?;
    assert_eq!(
        connection.current_setting("binary_as_string")?,
        Value::boolean(true)
    );
    let config = Config {
        load_extensions: false,
        ..Config::default()
    };
    let database = Database::open("", &config)?;
    let mut connection = database.connect()?;
    assert!(connection.current_setting("binary_as_string").is_err());
    connection.query("LOAD parquet")?;
    assert_eq!(
        connection.current_setting("binary_as_string")?,
        Value::boolean(false)
    );
    Ok(())
}

#[test]
fn startup_extension_options_respect_autoload_validate_and_keep_the_last_value() -> Result<()> {
    for (name, value) in [("TimeZone", "Asia/Jerusalem"), ("Calendar", "buddhist")] {
        let mut disabled = Config::default();
        disabled.set_option_by_name(name, Value::varchar(value))?;
        disabled.set_option_by_name("autoload_known_extensions", Value::boolean(false))?;
        let error = Database::open("", &disabled).expect_err("disabled autoload must reject the option");
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        assert_eq!(
            error.raw_message(),
            format!("The following options were not recognized: {name}")
        );
    }
    for (name, invalid, valid) in [
        ("TimeZone", "No/Such_Zone", "Asia/Jerusalem"),
        ("Calendar", "no_such_calendar", "buddhist"),
    ] {
        let mut config = Config::default();
        config.set_option_by_name(name, Value::varchar(invalid))?;
        let error = Database::open("", &config).expect_err("the extension callback must validate the value");
        assert_eq!(error.kind(), ErrorKind::NotImplemented);
        config.set_option_by_name(&name.to_ascii_lowercase(), Value::varchar(valid))?;
        let connection = Database::open("", &config)?.connect()?;
        assert_eq!(connection.current_setting(name)?, Value::varchar(valid));
    }
    let path = std::env::temp_dir().join(format!(
        "roastedduck-invalid-startup-setting-{}.duckdb",
        std::process::id()
    ));
    assert!(!path.exists());
    let mut config = Config::default();
    config.set_option_by_name("Calendar", Value::varchar("no_such_calendar"))?;
    let error = Database::open(path.to_string_lossy().as_ref(), &config)
        .expect_err("validation precedes opening or creating persistent storage");
    assert_eq!(error.kind(), ErrorKind::NotImplemented);
    assert!(!path.exists());
    Ok(())
}

#[test]
fn configured_extension_options_load_early_and_disabled_defaults_allow_explicit_load() -> Result<()> {
    let mut config = Config::default();
    config.set_option_by_name("TimeZone", Value::varchar("Asia/Jerusalem"))?;
    let mut con = Database::open("", &config)?.connect()?;
    assert_eq!(
        con.query("SELECT current_setting('TimeZone')")?.value(0, 0),
        Value::varchar("Asia/Jerusalem")
    );
    assert_eq!(
        con.query("SELECT json_object('x',7)->>'x'")?.value(0, 0),
        Value::varchar("7")
    );

    let config = Config {
        load_extensions: false,
        ..Config::default()
    };
    let database = Database::open("", &config)?;
    let mut con = database.connect()?;
    assert_eq!(
        con.query(
            "SELECT count(*) FROM duckdb_extensions() WHERE loaded AND extension_name IN ('json','icu')"
        )?
        .value(0, 0),
        Value::bigint(0)
    );
    con.query("LOAD json; LOAD icu")?;
    assert_eq!(
        con.query("SELECT json_object('x',7)->>'x'")?.value(0, 0),
        Value::varchar("7")
    );
    // Test the newly registered setting independently of the host's default zone.
    con.query("SET TimeZone='UTC'")?;
    assert_eq!(
        con.query("SELECT current_setting('TimeZone')")?.value(0, 0),
        Value::varchar("UTC")
    );
    Ok(())
}

#[test]
fn startup_config_rejects_custom_local_settings_but_accepts_generic_defaults() -> Result<()> {
    // DuckDB 2.0.1's DUCKDB_LOCAL custom options: no DBConfig global setter.
    for (name, value) in [
        ("active_grammar_extensions", "[]"),
        ("current_dialect", "duckdb"),
        ("enable_profiling", "json"),
        ("enable_progress_bar", "true"),
        ("enable_progress_bar_print", "false"),
        ("max_streaming_buffer_size", "1MB"),
        ("operator_memory_limit", "1GB"),
        ("profile_output", ""),
        ("profiling_coverage", "ALL"),
        ("profiling_mode", "standard"),
        ("profiling_output", ""),
        ("profiling_renderer_settings", "{}"),
        ("progress_bar_time", "1"),
        ("schema", "main"),
        ("search_path", "main"),
        ("streaming_buffer_size", "1MB"),
        ("tracked_metrics", "*"),
        ("SCHEMA", "main"),
    ] {
        let error = Config::default()
            .set_option_by_name(name, Value::varchar(value))
            .expect_err("a custom local setting has no DBConfig global setter");
        assert_eq!(error.kind(), ErrorKind::InvalidInput, "{name}");
        assert!(
            error.to_string().contains("as a global option"),
            "{name}: {error}"
        );
    }
    // Settings DuckDB 2.0.1 removed are unrecognized: the database refuses to open.
    for name in ["custom_profiling_settings", "enable_http_logging", "http_logging_output"] {
        let mut config = Config::default();
        config.set_option_by_name(name, Value::varchar(""))?;
        assert!(Database::open("", &config).is_err(), "{name}");
    }
    // Generic settings whose default scope is local still take a database-wide default.
    let mut config = Config::default();
    config.set_option_by_name("debug_force_external", Value::boolean(true))?;
    config.set_option_by_name("enable_caching_operators", Value::boolean(true))?;
    Database::open("", &config)?;
    let mut config = Config::default();
    config.set_option_by_name("default_order", Value::varchar("desc"))?;
    config.set_option_by_name("arrow_large_buffer_size", Value::boolean(true))?;
    let mut connection = Database::open("", &config)?.connect()?;
    assert_eq!(
        connection
            .query("SELECT current_setting('default_order')")?
            .value(0, 0),
        Value::varchar("DESC")
    );
    assert_eq!(
        connection
            .query("SELECT current_setting('arrow_large_buffer_size')")?
            .value(0, 0),
        Value::boolean(true)
    );
    Ok(())
}

#[test]
fn configured_access_mode_is_visible_in_current_setting_and_settings_table() -> Result<()> {
    for mode in ["automatic", "read_write"] {
        let mut config = Config::default();
        config.set_option_by_name("access_mode", Value::varchar(mode))?;
        let mut connection = Database::open("", &config)?.connect()?;
        let result = connection.query(
            "SELECT current_setting('access_mode'), value FROM duckdb_settings() WHERE name='access_mode'",
        )?;
        assert_eq!(result.value(0, 0), Value::varchar(mode));
        assert_eq!(result.value(1, 0), Value::varchar(mode));
    }
    Ok(())
}

#[test]
fn invalid_external_thread_count_fails_before_changing_the_setting() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    for input in ["-1", "'NaN'", "18446744073709551616"] {
        let error = connection
            .query(format!("SET external_threads={input}"))
            .expect_err("SET must reject values that cannot be cast to UBIGINT");
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        assert!(error.to_string().contains("Failed to cast value:"));
        assert_eq!(
            connection
                .query("SELECT current_setting('external_threads')")?
                .value(0, 0),
            Value::ubigint(1)
        );
    }
    connection.query("SET external_threads=0")?;
    assert_eq!(
        connection
            .query("SELECT current_setting('external_threads')")?
            .value(0, 0),
        Value::ubigint(0)
    );
    Ok(())
}

#[test]
fn disabling_persistent_secrets_does_not_read_configured_files() -> Result<()> {
    let directory = std::env::temp_dir().join(format!("roastedduck-secret-settings-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("create isolated secret fixture");
    let fixture = directory.join("bad.duckdb_secret");
    std::fs::write(&fixture, b"malformed synthetic fixture").expect("write isolated secret fixture");
    // Only a private file is read.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&fixture, std::fs::Permissions::from_mode(0o600))
            .expect("make the secret fixture private");
    }
    let mut config = Config::default();
    config.set_option_by_name("secret_directory", Value::varchar(directory.to_string_lossy()))?;
    config.set_option_by_name("allow_persistent_secrets", Value::boolean(false))?;
    let mut connection = Database::open("", &config)?.connect()?;
    assert_eq!(
        connection
            .query("SELECT count(*) FROM duckdb_secrets()")?
            .value(0, 0),
        Value::bigint(0)
    );

    let mut enabled = Config::default();
    enabled.set_option_by_name("secret_directory", Value::varchar(directory.to_string_lossy()))?;
    let mut connection = Database::open("", &enabled)?.connect()?;
    let error = connection
        .query("SELECT count(*) FROM duckdb_secrets()")
        .expect_err("the enabled control must actually read the malformed fixture");
    assert_eq!(error.kind(), ErrorKind::Serialization);
    Ok(())
}

#[test]
fn progress_time_enables_tracking_and_reset_restores_default() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query("SET enable_progress_bar=false")?;
    connection.query("SET progress_bar_time=0")?;
    assert_eq!(
        connection
            .query("SELECT current_setting('enable_progress_bar')")?
            .value(0, 0),
        Value::boolean(true)
    );
    connection.query("RESET progress_bar_time")?;
    assert_eq!(
        connection
            .query("SELECT current_setting('enable_progress_bar')")?
            .value(0, 0),
        Value::boolean(false)
    );
    Ok(())
}

/// A session value is read first (`Settings::Get`): a global `SET` or `RESET`, or a
/// `RESET` without a scope of an option that resets globally, leaves it; a session
/// `RESET` clears it, and the global value applies again (`PhysicalReset`).
#[test]
fn global_changes_leave_the_session_value() -> Result<()> {
    let database = Database::open_in_memory()?;
    let mut connection = database.connect()?;
    let setting = |connection: &mut roastedduck::Connection, name: &str| -> Result<Value> {
        Ok(connection
            .query(format!("SELECT current_setting('{name}')"))?
            .value(0, 0))
    };
    connection.query("SET SESSION default_order = 'DESC'")?;
    connection.query("SET GLOBAL default_order = 'ASC'")?;
    assert_eq!(setting(&mut connection, "default_order")?, Value::varchar("DESC"));
    connection.query("RESET GLOBAL default_order")?;
    connection.query("RESET default_order")?;
    assert_eq!(setting(&mut connection, "default_order")?, Value::varchar("DESC"));
    connection.query("RESET SESSION default_order")?;
    assert_eq!(setting(&mut connection, "default_order")?, Value::varchar("ASCENDING"));
    // Extension options: the session reset clears the session value.
    connection.query("SET SESSION binary_as_string = true")?;
    connection.query("SET GLOBAL binary_as_string = false")?;
    assert_eq!(setting(&mut connection, "binary_as_string")?, Value::boolean(true));
    connection.query("RESET binary_as_string")?;
    let scope = connection
        .query("SELECT value, scope FROM duckdb_settings() WHERE name = 'binary_as_string'")?;
    assert_eq!(
        (scope.value(0, 0), scope.value(1, 0)),
        (Value::varchar("false"), Value::varchar("GLOBAL"))
    );
    // `catalog_error_max_schemas` accepts NULL and reads it back.
    connection.query("SET catalog_error_max_schemas = NULL")?;
    assert!(setting(&mut connection, "catalog_error_max_schemas")?.is_null());
    // A format that does not exist leaves profiling off.
    assert!(connection.query("SET enable_profiling = ''").is_err());
    assert!(setting(&mut connection, "enable_profiling")?.is_null());
    Ok(())
}

/// The checks DuckDB 2.0.1's callbacks make on the settings M6 added (`custom_settings.cpp`).
#[test]
fn new_settings_are_validated_as_in_duckdb() -> Result<()> {
    let database = Database::open_in_memory()?;
    let mut connection = database.connect()?;
    let error =
        |connection: &mut roastedduck::Connection, sql: &str| connection.query(sql).unwrap_err().to_string();
    assert_eq!(
        error(&mut connection, "SET allow_extension_repositories = 'abc'"),
        "Invalid Input Error: Invalid value 'abc' for allow_extension_repositories: expected 'hosts', 'allowed', \
         'hosts_only' or 'forbidden'"
    );
    connection.query("SET allow_extension_repositories = 'hosts_only'")?;
    let loosen = "Invalid Input Error: allow_extension_repositories can only be tightened while the database is \
                  running: 'hosts' -> 'allowed' -> 'hosts_only' -> 'forbidden'";
    assert_eq!(error(&mut connection, "SET allow_extension_repositories = 'allowed'"), loosen);
    assert_eq!(error(&mut connection, "RESET allow_extension_repositories"), loosen);
    connection.query("SET allow_extension_repositories = 'FORBIDDEN'")?;
    assert_eq!(
        error(&mut connection, "SET current_dialect = 'duckdb'"),
        "Invalid Input Error: Dialect \"duckdb\" is not installed"
    );
    assert_eq!(
        error(&mut connection, "SET extension_repository_directory = '/tmp/repository'"),
        "Invalid Input Error: extension_repository_directory can only be set at startup while signature checking \
         is enabled (allow_unsigned_extensions=false)"
    );
    assert_eq!(
        error(&mut connection, "SET initial_column_segment_size = 7"),
        "Invalid Input Error: The initial column segment size must be at least 8 bytes (default block header \
         storage size)"
    );
    assert_eq!(
        error(&mut connection, "SET initial_column_segment_size = 24"),
        "Invalid Input Error: The initial column segment size must be a power of two"
    );
    for option in ["max_streaming_buffer_size", "allocator_bulk_deallocation_flush_threshold"] {
        assert_eq!(
            error(&mut connection, &format!("SET {option} = 'abc'")),
            "Parser Error: Memory must have a number (e.g. 1GB)"
        );
        connection.query(format!("SET {option} = '1GB'"))?;
        assert_eq!(
            connection
                .query(format!("SELECT current_setting('{option}')"))?
                .value(0, 0),
            Value::varchar("953.6 MiB")
        );
    }
    assert_eq!(
        error(&mut connection, "RESET standard_vector_size"),
        "Invalid Input Error: standard_vector_size is a read-only setting determined at compile time"
    );
    assert_eq!(
        error(&mut connection, "SET logging_sink = 'abc'"),
        "Invalid Input Error: Log sink 'abc' is not yet registered"
    );
    connection.query("SET debug_checkpoint_abort = 'before_wal_flush'")?;
    connection.query("RESET debug_checkpoint_abort")?;
    assert!(
        error(&mut connection, "SET debug_order_verification = 'abc'").starts_with(
            "Not implemented Error: Enum value: unrecognized value \"ABC\" for enum \"DebugOrderVerification\""
        )
    );
    Ok(())
}
