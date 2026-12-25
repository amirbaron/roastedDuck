/* Loadable C extension. All calls, including the two at the end of DuckDB
 * 2.0.1's v1 table, must go through the header's indirection macros. */
#include "duckdb_extension.h"

DUCKDB_EXTENSION_EXTERN

static void copy_bigint(duckdb_function_info info, duckdb_data_chunk input, duckdb_vector output) {
	(void)info;
	const int64_t *source = duckdb_vector_get_data(duckdb_data_chunk_get_vector(input, 0));
	int64_t *target = duckdb_vector_get_data(output);
	for (idx_t i = 0; i < duckdb_data_chunk_get_size(input); i++) {
		target[i] = source[i];
	}
}

DUCKDB_EXTENSION_ENTRYPOINT(duckdb_connection connection, duckdb_extension_info info,
                            struct duckdb_extension_access *access) {
#if DUCKDB_API_VERSION_AT_LEAST(1, 5, 6)
	duckdb_timestamp_ns ts = {-1234567890123456789LL};
	duckdb_value value = duckdb_create_timestamp_tz_ns(ts);
	bool valid = duckdb_get_type_id(duckdb_get_value_type(value)) == DUCKDB_TYPE_TIMESTAMP_TZ_NS &&
	             duckdb_get_timestamp_tz_ns(value).nanos == ts.nanos;
	duckdb_destroy_value(&value);
	if (!valid) {
		access->set_error(info, "TIMESTAMPTZ_NS round trip failed");
		return false;
	}
	duckdb_error_type kinds[] = {DUCKDB_ERROR_DATA_CORRUPTION, DUCKDB_ERROR_RESOURCE_IN_USE};
	for (size_t i = 0; i < sizeof(kinds) / sizeof(kinds[0]); i++) {
		duckdb_error_data error = duckdb_create_error_data(kinds[i], "test");
		bool matched = duckdb_error_data_error_type(error) == kinds[i];
		duckdb_destroy_error_data(&error);
		if (!matched) {
			access->set_error(info, "Error kind round trip failed");
			return false;
		}
	}
#endif
	duckdb_timestamp_struct date_time = {{2023, 2, 29}, {12, 30, 0, 42}};
	if (duckdb_to_timestamp(date_time).micros != 0) {
		access->set_error(info, "Invalid timestamp retained time of day");
		return false;
	}
	date_time.date = (duckdb_date_struct){1970, 1, 1};
	if (duckdb_to_timestamp(date_time).micros != 45000000042LL) {
		access->set_error(info, "Valid epoch day lost time of day");
		return false;
	}

	duckdb_scalar_function fn = duckdb_create_scalar_function();
	duckdb_scalar_function_set_name(fn, DUCKDB_EXTENSION_STR(DUCKDB_EXTENSION_NAME));
	duckdb_logical_type type = duckdb_create_logical_type(DUCKDB_TYPE_BIGINT);
	duckdb_scalar_function_add_parameter(fn, type);
	duckdb_scalar_function_set_return_type(fn, type);
	duckdb_destroy_logical_type(&type);
	duckdb_scalar_function_set_function(fn, copy_bigint);
	duckdb_state state = duckdb_register_scalar_function(connection, fn);
	duckdb_destroy_scalar_function(&fn);
	if (state != DuckDBSuccess) {
		access->set_error(info, "Could not register scalar callback");
		return false;
	}
	return true;
}
