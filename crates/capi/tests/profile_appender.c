/* Build against the public 2.0.1 header and run against either libduckdb. */
#include "duckdb.h"
#include <assert.h>
#include <string.h>

static void run(duckdb_connection con, const char *sql) {
	duckdb_result result;
	assert(duckdb_query(con, sql, &result) == DuckDBSuccess);
	duckdb_destroy_result(&result);
}

int main(void) {
	duckdb_database db;
	duckdb_connection con;
	assert(duckdb_open(NULL, &db) == DuckDBSuccess);
	assert(duckdb_connect(db, &con) == DuckDBSuccess);
	run(con, "CREATE TABLE t(i INT)");
	run(con, "ATTACH ':memory:' AS other");
	run(con, "CREATE TABLE other.t(i INT)");

	/* The target was resolved at creation, before the default database changed. */
	duckdb_appender appender;
	assert(duckdb_appender_create(con, NULL, "t", &appender) == DuckDBSuccess);
	assert(duckdb_append_int32(appender, 42) == DuckDBSuccess);
	assert(duckdb_appender_end_row(appender) == DuckDBSuccess);
	run(con, "USE other");
	assert(duckdb_appender_close(appender) == DuckDBSuccess);
	assert(duckdb_appender_destroy(&appender) == DuckDBSuccess);
	duckdb_result result;
	assert(duckdb_query(con, "SELECT (SELECT i FROM memory.t), (SELECT count(*) FROM other.t)", &result) ==
	       DuckDBSuccess);
	assert(duckdb_value_int32(&result, 0, 0) == 42);
	assert(duckdb_value_int64(&result, 1, 0) == 0);
	duckdb_destroy_result(&result);

	run(con, "PRAGMA enable_profiling='no_output'");
	run(con, "SET tracked_metrics=['query.cpu_time','query.sql','operator.extra_info']");
	run(con, "SELECT 42");
	duckdb_profiling_info root = duckdb_get_profiling_info(con);
	assert(root);
	assert(duckdb_profiling_info_get_child_count(root) == 2);
	assert(!duckdb_profiling_info_get_value(root, "query.sql"));
	duckdb_value extra = duckdb_profiling_info_get_value(duckdb_profiling_info_get_child(root, 0), "extra_info");
	assert(extra && duckdb_get_type_id(duckdb_get_value_type(extra)) == DUCKDB_TYPE_MAP);
	duckdb_destroy_value(&extra);
	duckdb_profiling_info group = duckdb_profiling_info_get_child(root, 1);
	duckdb_value time = duckdb_profiling_info_get_value(group, "CPU_TIME");
	assert(time && duckdb_get_type_id(duckdb_get_value_type(time)) == DUCKDB_TYPE_DOUBLE);
	duckdb_destroy_value(&time);
	assert(duckdb_get_profiling_info(con) == root);
	duckdb_value sql = duckdb_profiling_info_get_value(group, "sql");
	char *text = duckdb_get_varchar(sql);
	assert(text && strcmp(text, "SELECT 42") == 0);
	duckdb_free(text);
	duckdb_destroy_value(&sql);
	duckdb_disconnect(&con);
	duckdb_close(&db);
	return 0;
}
