// C ABI between the Rust sqllogictest runner (tools/slt) and the C++ DuckDB 2.0.1 oracle.
//
// The surface is tailored to the runner: every function corresponds to one step of DuckDB's own
// `test/sqlite` runner (SQLLogicTestRunner / TestResultHelper) that needs engine internals.
//
// Conventions:
// - Input strings are passed as (pointer, length) pairs and need not be NUL-terminated.
// - `char **error` out-parameters receive a malloc'd message on failure; free it with
//   `slt_string_free`. They are left untouched on success.
// - Strings returned by accessors are owned by the handle they come from.
// - Handles are not thread-safe, except that different connections may be used from
//   different threads concurrently.
#ifndef SLT_ORACLE_H
#define SLT_ORACLE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define SLT_ORACLE_ABI_VERSION 3

typedef struct slt_config slt_config;   // duckdb::DBConfig
typedef struct slt_db slt_db;           // duckdb::DuckDB
typedef struct slt_conn slt_conn;       // duckdb::Connection
typedef struct slt_result slt_result;   // a materialized result plus its rendered values
typedef struct slt_session slt_session; // client state carried across `restart`

// Outcome of `slt_db_load_extension` (duckdb::ExtensionLoadResult, plus an error case).
#define SLT_EXTENSION_LOADED 0
#define SLT_EXTENSION_UNKNOWN 1
#define SLT_EXTENSION_NOT_LOADED 2
#define SLT_EXTENSION_ERROR -1

// Column classes used by the runner's value comparison.
#define SLT_COLUMN_OTHER 0
#define SLT_COLUMN_NUMERIC 1
#define SLT_COLUMN_BOOLEAN 2

// Settings `require` inspects on the runner's configuration.
#define SLT_SETTING_DEFAULT_BLOCK_SIZE 0
#define SLT_SETTING_AUTOLOAD_KNOWN_EXTENSIONS 1
#define SLT_SETTING_ALLOW_UNSIGNED_EXTENSIONS 2
#define SLT_SETTING_VACUUM_REBUILD_INDEXES 3

// Outcome of `slt_conn_get_variable`.
#define SLT_VARIABLE_UNDEFINED 0
#define SLT_VARIABLE_DEFINED 1
#define SLT_VARIABLE_NULL 2
#define SLT_VARIABLE_ERROR -1

int32_t slt_abi_version(void);
// DUCKDB_BUILD_DIRECTORY of the DuckDB build the shim was compiled against.
const char *slt_build_directory(void);
void slt_string_free(char *str);

// The runner's database configuration: GetTestConfig() plus `load_extensions = false`.
slt_config *slt_config_new(char **error);
void slt_config_free(slt_config *config);
bool slt_config_set_option(slt_config *config, const char *name, size_t name_len, const char *value,
                           size_t value_len, char **error);
// `load ... readonly|readwrite`: access mode plus use_temporary_directory.
void slt_config_set_read_only(slt_config *config, bool read_only);
bool slt_config_set_storage_version(slt_config *config, const char *version, size_t version_len, char **error);
void slt_config_inherit_storage_version(slt_config *config, const slt_db *db);
uint64_t slt_config_setting(const slt_config *config, int32_t setting);

// The database part of SQLLogicTestRunner::CreateDatabase: opens the database (a prefixed path
// such as `ducklake:` resolves its extension from the local build repository) and installs the
// static test extensions (debug_fs), like the unittest driver.
slt_db *slt_db_open(const char *path, size_t path_len, slt_config *config, char **error);
void slt_db_free(slt_db *db);
// SQLLogicTestRunner::ConfigureDefaultInMemoryTemporaryDirectory with the directory the runner
// computed (`<test dir>/sqllogic_temp_<test name>`).
bool slt_db_configure_default_temp_directory(slt_db *db, const char *path, size_t path_len, const char *temp_dir,
                                             size_t temp_dir_len, char **error);
// SQLLogicTestRunner::LoadExtension in the NONE autoloading mode.
int32_t slt_db_load_extension(slt_db *db, const char *name, size_t name_len, char **error);

slt_conn *slt_conn_new(slt_db *db, char **error);
void slt_conn_free(slt_conn *conn);
// enable_progress_bar = true, print_progress_bar = false (SQLLogicTestRunner::ConnectToDatabase).
void slt_conn_set_test_client_options(slt_conn *conn);
// ExtensionLoader::RefreshSearchPath after a `require` loaded an extension.
void slt_conn_refresh_search_path(slt_conn *conn);
// ClientConfig::GetUserVariable. As a scalar the value is `Value::ToString()`; as a list it is cast
// to VARCHAR[] and every child is returned. The values are read with `slt_result_value`.
int32_t slt_conn_get_variable(slt_conn *conn, const char *name, size_t name_len, bool as_list, slt_result **values,
                              char **error);

// RestartCommand: copies the running database's options and user settings into `config` and
// captures the main connection's client config, search path and query log path.
slt_session *slt_session_save(slt_conn *main_conn, slt_config *config);
bool slt_session_restore(slt_conn *main_conn, const slt_session *session, char **error);
void slt_session_free(slt_session *session);

// Command::ExecuteQuery: runs `sql` buffer-managed; never returns NULL. A positive
// `timeout_seconds` arms the runner's QueryWatchdog; `timed_out` reports whether it fired and the
// query ended in an INTERRUPT error.
slt_result *slt_query(slt_conn *conn, const char *sql, size_t sql_len, double timeout_seconds, bool *timed_out);
// roastedDuck's `stream` record: prepares `sql` and runs it as the C API's streaming pending results
// do (duckdb_pending_prepared_streaming, then duckdb_execute_pending): a statement that
// StreamsByDefault streams, any other is completed. Fetches up to `chunks` chunks, then closes the
// result before its end, as duckdb_destroy_result does. Never returns NULL; the result carries the
// error, if any, and no rows.
slt_result *slt_query_closing_early(slt_conn *conn, const char *sql, size_t sql_len, uint64_t chunks);
void slt_result_free(slt_result *result);
// The error message (ErrorData::Message), or NULL on success.
const char *slt_result_error(const slt_result *result);
uint64_t slt_result_column_count(const slt_result *result);
uint64_t slt_result_row_count(const slt_result *result);
const char *slt_result_column_name(const slt_result *result, uint64_t column);
const char *slt_result_column_type(const slt_result *result, uint64_t column);
int32_t slt_result_column_class(const slt_result *result, uint64_t column);

// TestResultHelper::DuckDBConvertResult using `context` for casts. On success the values are
// available row-major through `slt_result_value`.
bool slt_result_render(slt_result *result, slt_conn *context, bool original_sqlite_test, char **error);
uint64_t slt_result_value_count(const slt_result *result);
const char *slt_result_value(const slt_result *result, uint64_t index, size_t *len);

// The numeric branch of TestResultHelper::CompareValues: casts both strings to the column type
// with `context` and compares them with Value::ValuesAreEqual.
bool slt_values_equal(slt_conn *context, const slt_result *result, uint64_t column, const char *actual,
                      size_t actual_len, const char *expected, size_t expected_len);

// TestResultHelper::LoadResultFromFile. Returns a result whose rendered values and column count
// hold the file contents, or an error result.
slt_result *slt_load_result_file(slt_conn *context, const char *path, size_t path_len, const char *const *names,
                                 const size_t *name_lens, uint64_t name_count);

#ifdef __cplusplus
}
#endif

#endif // SLT_ORACLE_H
