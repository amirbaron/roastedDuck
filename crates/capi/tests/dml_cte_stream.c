/* Public-C-API regression (M3 part 1 review, B1): data-modifying CTEs whose result the client
 * destroys before its end. Run unchanged against C++ and Rust libduckdb:
 *   cc -std=c11 -Wall -Werror -I <duckdb>/src/include dml_cte_stream.c -L <lib dir> -lduckdb \
 *      -Wl,-rpath,<lib dir> -o dml_cte_stream && ./dml_cte_stream
 * A SELECT streams only if it returns rows: a body without RETURNING makes it return changed
 * rows, so it runs to its end and its writes stay. A stream destroyed before its end abandons
 * its statement: the auto-commit transaction is rolled back and an explicit one aborted. */
#include "duckdb.h"
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

static duckdb_database database;
static duckdb_connection connection;

static void run(const char *sql) {
    duckdb_result result;
    if (duckdb_query(connection, sql, &result) != DuckDBSuccess) {
        fprintf(stderr, "%s: %s\n", sql, duckdb_result_error(&result));
        assert(false);
    }
    duckdb_destroy_result(&result);
}

static void open_fresh(void) {
    assert(duckdb_open(NULL, &database) == DuckDBSuccess);
    assert(duckdb_connect(database, &connection) == DuckDBSuccess);
    run("CREATE TABLE u(i INTEGER)");
    run("INSERT INTO u VALUES (1), (2), (3)");
}

static void close_db(void) {
    duckdb_disconnect(&connection);
    duckdb_close(&database);
}

/* count(*) * 1000 + sum(i) of u. */
static int64_t state(void) {
    duckdb_result result;
    assert(duckdb_query(connection, "SELECT count(*) * 1000 + sum(i) FROM u", &result) == DuckDBSuccess);
    int64_t value = duckdb_value_int64(&result, 0, 0);
    duckdb_destroy_result(&result);
    return value;
}

/* duckdb_pending_prepared_streaming, duckdb_execute_pending, `chunks` fetches, then destroy.
 * Returns whether the result streamed. */
static bool pending_stream(const char *sql, int chunks) {
    duckdb_prepared_statement statement;
    duckdb_pending_result pending;
    duckdb_result result;
    assert(duckdb_prepare(connection, sql, &statement) == DuckDBSuccess);
    assert(duckdb_pending_prepared_streaming(statement, &pending) == DuckDBSuccess);
    assert(duckdb_execute_pending(pending, &result) == DuckDBSuccess);
    bool streaming = duckdb_result_is_streaming(result);
    for (int i = 0; i < chunks; i++) {
        duckdb_data_chunk chunk = duckdb_fetch_chunk(result);
        if (!chunk) {
            break;
        }
        duckdb_destroy_data_chunk(&chunk);
    }
    duckdb_destroy_result(&result);
    duckdb_destroy_pending(&pending);
    duckdb_destroy_prepare(&statement);
    return streaming;
}

static void test_bodies_without_returning(void) {
    open_fresh();
    assert(!pending_stream("WITH d AS (DELETE FROM u WHERE i = 1) SELECT 'done'", 1));
    assert(state() == 2005);
    assert(!pending_stream("WITH x AS (INSERT INTO u VALUES (10)) SELECT * FROM range(100000)", 1));
    assert(state() == 3015);
    assert(!pending_stream("WITH x AS (UPDATE u SET i = -i WHERE i = 2) SELECT 42", 0));
    assert(state() == 3011);
    close_db();
}

static void test_returning_bodies(void) {
    open_fresh();
    assert(pending_stream("WITH x AS (INSERT INTO u VALUES (7) RETURNING *) SELECT 42", 1));
    assert(state() == 3006);
    assert(pending_stream("WITH x AS (INSERT INTO u VALUES (7) RETURNING *) SELECT * FROM range(100000)", 1));
    assert(state() == 3006);
    /* Read to its end, the stream commits. */
    assert(pending_stream("WITH x AS (INSERT INTO u VALUES (7) RETURNING *) SELECT 42", 2));
    assert(state() == 4013);
    close_db();
}

static void test_explicit_transaction(void) {
    open_fresh();
    run("BEGIN");
    assert(pending_stream("WITH x AS (INSERT INTO u VALUES (7) RETURNING *) SELECT 42", 1));
    duckdb_result result;
    assert(duckdb_query(connection, "SELECT 1", &result) == DuckDBError);
    assert(strstr(duckdb_result_error(&result), "Current transaction is aborted") != NULL);
    duckdb_destroy_result(&result);
    run("ROLLBACK");
    run("BEGIN");
    assert(!pending_stream("WITH x AS (INSERT INTO u VALUES (7)) SELECT 42", 1));
    assert(pending_stream("SELECT * FROM range(100000)", 1));
    run("COMMIT");
    assert(state() == 4013);
    close_db();
}

static void test_execute_streaming_without_result(void) {
    open_fresh();
    duckdb_prepared_statement statement;
    /* Without an out_result, a statement that writes runs to its end. */
    assert(duckdb_prepare(connection, "WITH x AS (INSERT INTO u VALUES (7) RETURNING *) SELECT 42", &statement) ==
           DuckDBSuccess);
    assert(duckdb_execute_prepared_streaming(statement, NULL) == DuckDBSuccess);
    duckdb_destroy_prepare(&statement);
    assert(state() == 4013);
    close_db();
}

static void test_abandoned_pending(void) {
    open_fresh();
    duckdb_prepared_statement statement;
    duckdb_pending_result pending;
    assert(duckdb_prepare(connection, "WITH x AS (INSERT INTO u VALUES (7)) SELECT 42", &statement) == DuckDBSuccess);
    assert(duckdb_pending_prepared_streaming(statement, &pending) == DuckDBSuccess);
    duckdb_pending_execute_task(pending);
    duckdb_destroy_pending(&pending);
    duckdb_destroy_prepare(&statement);
    assert(state() == 3006);
    close_db();
}

static void test_open_writing_stream(void) {
    open_fresh();
    duckdb_prepared_statement stmt;
    duckdb_result stream, refused;
    const char *sql = "WITH x AS (INSERT INTO u VALUES (7) RETURNING *) SELECT * FROM range(100000)";
    assert(duckdb_prepare(connection, sql, &stmt) == DuckDBSuccess);
    assert(duckdb_execute_prepared_streaming(stmt, &stream) == DuckDBSuccess);
    duckdb_data_chunk chunk = duckdb_fetch_chunk(stream);
    assert(chunk);
    duckdb_destroy_data_chunk(&chunk);
    assert(duckdb_query(connection, "SELECT count(*) FROM u", &refused) == DuckDBError);
    assert(duckdb_result_error_type(&refused) == DUCKDB_ERROR_RESOURCE_IN_USE);
    duckdb_destroy_result(&refused);
    chunk = duckdb_fetch_chunk(stream);
    assert(chunk);
    duckdb_destroy_data_chunk(&chunk);
    duckdb_destroy_result(&stream);
    duckdb_destroy_prepare(&stmt);
    assert(state() == 3006);
    close_db();
}

int main(void) {
    test_open_writing_stream();
    test_bodies_without_returning();
    test_returning_bodies();
    test_explicit_transaction();
    test_execute_streaming_without_result();
    test_abandoned_pending();
    printf("dml_cte_stream: ok\n");
    return 0;
}
