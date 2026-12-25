/* A schema argument of the C API is one name (an `Identifier`), never a schema path: "a.b" names
 * the schema "a.b", not the schema b nested in a (M3 part 1 review, backlog 2). Run against
 * DuckDB 2.0.1's libduckdb and roastedDuck's, which must agree. */
#include "duckdb.h"
#include <assert.h>
#include <stdio.h>
#include <string.h>

static void run(duckdb_connection connection, const char *sql) {
    duckdb_result result;
    if (duckdb_query(connection, sql, &result) != DuckDBSuccess) {
        fprintf(stderr, "%s: %s\n", sql, duckdb_result_error(&result));
        assert(0);
    }
    duckdb_destroy_result(&result);
}

static int64_t scalar(duckdb_connection connection, const char *sql) {
    duckdb_result result;
    assert(duckdb_query(connection, sql, &result) == DuckDBSuccess);
    int64_t value = duckdb_value_int64(&result, 0, 0);
    duckdb_destroy_result(&result);
    return value;
}

int main(void) {
    duckdb_database database = NULL;
    duckdb_connection connection = NULL;
    assert(duckdb_open(NULL, &database) == DuckDBSuccess);
    assert(duckdb_connect(database, &connection) == DuckDBSuccess);
    run(connection, "CREATE SCHEMA a; CREATE SCHEMA a.b; CREATE TABLE a.b.t(i INTEGER, j INTEGER)");
    run(connection, "CREATE SCHEMA \"a.b\"; CREATE TABLE \"a.b\".t(k INTEGER)");

    /* The table description of schema "a.b" is the one-column table. */
    duckdb_table_description description = NULL;
    assert(duckdb_table_description_create_ext(connection, NULL, "a.b", "t", &description) == DuckDBSuccess);
    assert(duckdb_table_description_get_column_count(description) == 1);
    char *name = duckdb_table_description_get_column_name(description, 0);
    assert(name && strcmp(name, "k") == 0);
    duckdb_free(name);
    duckdb_table_description_destroy(&description);
    /* Schema "b" alone is no schema, and the nested path is not reachable through a name. */
    assert(duckdb_table_description_create_ext(connection, NULL, "b", "t", &description) == DuckDBError);
    duckdb_table_description_destroy(&description);
    assert(duckdb_table_description_create_ext(connection, "a", "b", "t", &description) == DuckDBError);
    duckdb_table_description_destroy(&description);

    /* The appender of schema "a.b" appends to the one-column table. */
    duckdb_appender appender = NULL;
    assert(duckdb_appender_create(connection, "a.b", "t", &appender) == DuckDBSuccess);
    assert(duckdb_appender_column_count(appender) == 1);
    assert(duckdb_append_int32(appender, 7) == DuckDBSuccess);
    assert(duckdb_appender_end_row(appender) == DuckDBSuccess);
    assert(duckdb_appender_destroy(&appender) == DuckDBSuccess);
    assert(scalar(connection, "SELECT count(*) FROM \"a.b\".t WHERE k = 7") == 1);
    assert(scalar(connection, "SELECT count(*) FROM a.b.t") == 0);
    appender = NULL;
    assert(duckdb_appender_create(connection, "b", "t", &appender) == DuckDBError);
    duckdb_appender_destroy(&appender);

    duckdb_disconnect(&connection);
    duckdb_close(&database);
    printf("schema_names: ok\n");
    return 0;
}
