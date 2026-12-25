SELECT count(*) AS n, sum(id) AS ids FROM orders;
SELECT schema_name FROM duckdb_schemas() WHERE database_name = current_database() ORDER BY ALL;
SELECT table_name FROM duckdb_tables() ORDER BY ALL;
SELECT count(*) AS indexes FROM duckdb_indexes();
SELECT count(*) AS sequences FROM duckdb_sequences();
SELECT count(*) AS views FROM duckdb_views() WHERE NOT internal;
SELECT count(*) AS types FROM duckdb_types() WHERE NOT internal AND database_name = current_database();
SELECT count(*) AS functions FROM duckdb_functions() WHERE NOT internal AND database_name = current_database();
