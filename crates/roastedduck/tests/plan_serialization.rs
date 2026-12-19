//! Execute the reconstructed trees with both planner verification stages enabled.
use roastedduck::{Database, Result, Value};

#[test]
fn bound_and_optimized_plans_keep_values_and_column_order() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("SET debug_verify_serializer = true")?;
    con.query("SET debug_verify_column_bindings = true")?;
    let result = con.query("SELECT i, abs(i) AS magnitude FROM (VALUES (-3), (2), (7)) t(i) WHERE i < 5 ORDER BY magnitude LIMIT 1")?;
    assert_eq!(result.value(0, 0), Value::integer(2));
    assert_eq!(result.value(1, 0), Value::integer(2));
    let result = con.query("WITH x AS MATERIALIZED (SELECT 42 AS n) SELECT count(*), min(n) FROM x")?;
    assert_eq!(result.value(0, 0), Value::bigint(1));
    assert_eq!(result.value(1, 0), Value::integer(42));
    Ok(())
}

#[test]
fn table_and_function_scans_survive_verification() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("CREATE TABLE numbers AS SELECT i, 2*i AS doubled FROM range(6) t(i)")?;
    con.query("SET debug_verify_serializer = true")?;
    let result = con.query("SELECT sum(doubled) FROM numbers WHERE i > 2")?;
    assert_eq!(result.value(0, 0), Value::hugeint(24));
    let result = con.query("SELECT count(*) FROM range(10000) USING SAMPLE 31 ROWS (system,42)")?;
    assert_eq!(result.value(0, 0), Value::bigint(31));
    Ok(())
}

#[test]
fn aliased_positional_arguments_remain_positional() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("SET debug_verify_serializer = true")?;
    let result = con.query("SELECT least((SELECT 41), (SELECT 42), (SELECT 43))")?;
    assert_eq!(result.value(0, 0), Value::integer(41));
    let result = con.query("SELECT struct_pack(a := 41, b := 42).b")?;
    assert_eq!(result.value(0, 0), Value::integer(42));
    Ok(())
}

#[test]
fn repeated_parameters_are_shared_across_round_trips() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("SET debug_verify_serializer = true")?;
    con.query("PREPARE duplicated AS SELECT $1::INTEGER + $1::INTEGER")?;
    for n in [4, 11, -2] {
        let result = con.query(format!("EXECUTE duplicated({n})"))?;
        assert_eq!(result.value(0, 0), Value::integer(n + n));
    }
    Ok(())
}

#[test]
fn typed_arguments_keep_decimal_scale_and_list_shape() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("SET debug_verify_serializer = true")?;
    let result = con.query("SELECT (1.00::DECIMAL(18,2) + 2.00::DECIMAL(18,2))::VARCHAR, reservoir_quantile(i,[0.0,1.0])::VARCHAR FROM (VALUES (1.10::DECIMAL(10,2)), (2.20::DECIMAL(10,2))) t(i)")?;
    assert_eq!(result.value(0, 0), Value::varchar("3.00"));
    assert_eq!(result.value(1, 0), Value::varchar("[1.10, 2.20]"));
    Ok(())
}

#[test]
fn verified_invoke_keeps_parameter_names_and_captured_values() -> Result<()> {
    use roastedduck_serde::{SerializationOptions, binary::BinarySerializer};

    let mut con = Database::open_in_memory()?.connect()?;
    con.query("SET debug_verify_serializer = true")?;
    let sql = "SELECT invoke(lambda numerator, divisor: numerator // divisor + n, 21, 4) AS result
               FROM (VALUES (7)) t(n)";
    let statement = roastedduck_parser::parse(sql)?.pop().expect("SELECT");
    let plan = con.logical_plan(sql, statement)?;
    let bytes = BinarySerializer::serialize(&plan, SerializationOptions::default())?;
    for name in ["numerator", "divisor"] {
        // The lambda is present as a child and in the invoke bind data.
        assert!(bytes.windows(name.len()).filter(|s| *s == name.as_bytes()).count() >= 2);
    }
    assert_eq!(con.query(sql)?.value(0, 0), Value::integer(12));
    Ok(())
}

#[test]
fn materialized_scan_projects_by_source_index_and_retains_row_counts() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("SET debug_verify_serializer=true")?;
    con.query("SET debug_verify_column_bindings=true")?;
    let result=con.query("SELECT column_type, column_name, column_type FROM (DESCRIBE SELECT 1 AS i, 'str' AS s) ORDER BY column_name")?;
    assert_eq!(result.value(0, 0), Value::varchar("INTEGER"));
    assert_eq!(result.value(1, 0), Value::varchar("i"));
    assert_eq!(result.value(2, 1), Value::varchar("VARCHAR"));
    let result = con.query("SELECT count(*) FROM (DESCRIBE SELECT true AS x, false AS y)")?;
    assert_eq!(result.value(0, 0), Value::bigint(2));
    Ok(())
}

#[test]
fn compressed_json_ordering_preserves_the_alias() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("CREATE TABLE json_ordering(v JSON)")?;
    con.query("INSERT INTO json_ordering VALUES ('2'), ('1'), (NULL), ('1')")?;
    con.query("SET debug_verify_serializer=true")?;
    let result = con.query("SELECT v,typeof(v) FROM json_ordering ORDER BY v NULLS LAST")?;
    assert_eq!(result.value(0, 0).as_str(), Some("1"));
    assert_eq!(result.value(1, 0), Value::varchar("JSON"));
    assert!(result.value(0, 3).is_null());
    Ok(())
}
