// Included before each C++ unit test of duckdb-httpfs. The tests keep DuckDB's utility
// classes; databases, connections and files are those of roastedduck (src/lib.rs). DuckDB's
// headers come first, because the macros at the end would change them.
#pragma once

#include "catch.hpp"
#include "duckdb.hpp"
#include "duckdb/catalog/catalog.hpp"
#include "duckdb/catalog/catalog_entry/table_function_catalog_entry.hpp"
#include "duckdb/catalog/catalog_transaction.hpp"
#include "duckdb/common/array.hpp"
#include "duckdb/common/error_data.hpp"
#include "duckdb/common/exception.hpp"
#include "duckdb/common/file_system.hpp"
#include "duckdb/common/limits.hpp"
#include "duckdb/common/local_file_system.hpp"
#include "duckdb/common/multi_file/multi_file_list.hpp"
#include "duckdb/common/multi_file/multi_file_reader.hpp"
#include "duckdb/common/mutex.hpp"
#include "duckdb/common/open_file_info.hpp"
#include "duckdb/common/serializer/async_file_writer.hpp"
#include "duckdb/common/string_util.hpp"
#include "duckdb/common/types/value.hpp"
#include "duckdb/common/unordered_map.hpp"
#include "duckdb/execution/operator/helper/physical_set.hpp"
#include "duckdb/main/client_context.hpp"
#include "duckdb/main/client_context_file_opener.hpp"
#include "duckdb/main/config.hpp"
#include "duckdb/main/extension/extension_loader.hpp"
#include "duckdb/main/extension_helper.hpp"
#include "duckdb/main/http/http_retry_budget.hpp"
#include "duckdb/main/http/http_transport_manager.hpp"
#include "duckdb/main/secret/secret.hpp"
#include "duckdb/main/secret/secret_manager.hpp"
#include "duckdb/storage/buffer_manager.hpp"
#include "duckdb/storage/external_file_cache/caching_file_system.hpp"
#include "duckdb/storage/object_cache.hpp"
#include "duckdb/storage/storage_info.hpp"

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <functional>
#include <future>
#include <mutex>
#include <thread>

extern "C" {
struct RdBytes {
	const uint8_t *data;
	size_t length;
};
struct RdError;
struct RdInstance;
struct RdSession;
struct RdRows;
struct RdClient;
struct RdFile;

uint32_t rd_error_kind(const RdError *error);
RdBytes rd_error_message(const RdError *error);
bool rd_error_info(const RdError *error, size_t index, RdBytes *key, RdBytes *value);
void rd_error_free(RdError *error);
RdInstance *rd_open(void (*refresh)(void *), void *argument, RdError **error);
void rd_close(RdInstance *instance);
RdSession *rd_connect(const RdInstance *instance, RdError **error);
void rd_disconnect(RdSession *session);
RdRows *rd_query(const RdSession *session, RdBytes sql, RdError **error);
size_t rd_columns(const RdRows *rows);
size_t rd_cells(const RdRows *rows);
uint32_t rd_cell(const RdRows *rows, size_t index, RdBytes *bytes);
void rd_rows_free(RdRows *rows);
RdClient *rd_client(const RdSession *session, RdError **error);
void rd_client_free(RdClient *client);
RdFile *rd_file_open(const RdClient *client, RdBytes path, uint32_t flags, RdError **error);
size_t rd_file_read(const RdFile *file, uint64_t offset, uint8_t *data, size_t length, RdError **error);
size_t rd_file_write(const RdFile *file, uint64_t offset, RdBytes bytes, RdError **error);
void rd_file_sync(const RdFile *file, RdError **error);
void rd_file_close(const RdFile *file, RdError **error);
void rd_file_abort(const RdFile *file, RdError **error);
uint64_t rd_file_size(const RdFile *file, RdError **error);
RdBytes rd_file_version(RdFile *file, RdError **error);
bool rd_file_throughput(const RdFile *file, double *latency, double *bandwidth);
void rd_file_free(RdFile *file);
RdRows *rd_glob(const RdClient *client, RdBytes pattern, RdError **error);
void rd_remove(const RdClient *client, const RdBytes *paths, size_t count, bool together, RdError **error);
}

namespace duckdb {

inline RdBytes RdGive(const string &text) {
	return RdBytes {reinterpret_cast<const uint8_t *>(text.data()), text.size()};
}

inline string RdTake(RdBytes bytes) {
	return string(reinterpret_cast<const char *>(bytes.data), bytes.length);
}

inline ErrorData RdTakeError(RdError *error) {
	auto type = static_cast<ExceptionType>(rd_error_kind(error));
	auto message = RdTake(rd_error_message(error));
	unordered_map<string, string> info;
	RdBytes key, value;
	for (size_t i = 0; rd_error_info(error, i, &key, &value); i++) {
		info[RdTake(key)] = RdTake(value);
	}
	rd_error_free(error);
	// The text of an exception with extra information is JSON, which ErrorData takes apart.
	return ErrorData(Exception(info, type, message));
}

//! Calls a function that takes an error as its last argument, and throws that error.
template <class F, class... ARGS>
auto RdCall(F function, ARGS... args) {
	RdError *error = nullptr;
	auto check = [&]() {
		if (error) {
			RdTakeError(error).Throw();
		}
	};
	if constexpr (std::is_void_v<decltype(function(args..., &error))>) {
		function(args..., &error);
		check();
	} else {
		auto result = function(args..., &error);
		check();
		return result;
	}
}

// The tests' own secret provider counts how often a secret is created. Here it is `config`;
// S3TestHelper asks for the counts by the `TEST_ID` of the secret.
struct RdRefreshes {
	mutex lock;
	string test_id;
	string fresh_key;
};
void RdRecordProviderCall(const string &test_id, const string &key_id);

inline void RdOnRefresh(void *argument) {
	auto &refreshes = *reinterpret_cast<RdRefreshes *>(argument);
	string test_id, key;
	{
		lock_guard<mutex> guard(refreshes.lock);
		test_id = refreshes.test_id;
		key = refreshes.fresh_key;
	}
	RdRecordProviderCall(test_id, key);
}

struct RdNoInstance {};

class RdDuckDB {
public:
	explicit RdDuckDB(std::nullptr_t) : instance(RdCall(rd_open, RdOnRefresh, static_cast<void *>(&refreshes))) {
	}
	~RdDuckDB() {
		rd_close(instance);
	}
	RdDuckDB(const RdDuckDB &) = delete;

	bool ExtensionIsLoaded(const string &) const {
		return true;
	}

	RdRefreshes refreshes;
	RdInstance *instance;
};

class RdCollection {
public:
	idx_t Count() const {
		return rows.size();
	}
	Value GetValue(idx_t column, idx_t row) const {
		return rows.at(row).at(column);
	}
	const RdCollection &GetRows() const {
		return *this;
	}

	vector<vector<Value>> rows;
};

class RdQueryResult {
public:
	bool HasError() const {
		return error.HasError();
	}
	const string &GetError() {
		return error.Message();
	}
	ErrorData &GetErrorObject() {
		return error;
	}
	ExceptionType GetErrorType() const {
		return error.Type();
	}
	idx_t RowCount() const {
		return collection.Count();
	}
	Value GetValue(idx_t column, idx_t row) const {
		return collection.GetValue(column, row);
	}
	RdCollection &Collection() {
		if (HasError()) {
			error.Throw();
		}
		return collection;
	}

	ErrorData error;
	RdCollection collection;
};

class RdConnection;

class RdContext {
public:
	explicit RdContext(RdSession *session) : session(session) {
	}
	~RdContext() {
		if (client) {
			rd_client_free(client);
		}
	}
	//! The client state behind the file system. Asking for it is a query, which ends what the
	//! file system remembers for one query, so that is only done after another query.
	RdClient &Client() {
		lock_guard<mutex> guard(lock);
		if (client && !changed) {
			return *client;
		}
		auto fresh = RdCall(rd_client, session);
		changed = false;
		if (client) {
			rd_client_free(client);
		}
		client = fresh;
		return *client;
	}

	RdSession *session;
	mutex lock;
	RdClient *client = nullptr;
	std::atomic<bool> changed {true};
};

struct RdQueryContext {
	RdQueryContext() = default;
	explicit RdQueryContext(RdContext &) {
	}
};

string RdTranslate(RdRefreshes &refreshes, string sql, bool &records);

class RdConnection {
public:
	explicit RdConnection(RdDuckDB &db)
	    : refreshes(db.refreshes), session(RdCall(rd_connect, static_cast<const RdInstance *>(db.instance))),
	      context(make_shared_ptr<RdContext>(session)) {
	}
	~RdConnection() {
		context.reset();
		rd_disconnect(session);
	}
	RdConnection(const RdConnection &) = delete;

	template <class... ARGS>
	unique_ptr<RdQueryResult> Query(const string &query, ARGS... args) {
		vector<Value> values {Value(args)...};
		string sql;
		idx_t next = 0;
		bool quoted = false;
		for (auto c : query) {
			quoted ^= c == '\'';
			if (c == '?' && !quoted && next < values.size()) {
				sql += values[next++].ToSQLString();
			} else {
				sql += c;
			}
		}
		return Run(sql);
	}
	void BeginTransaction() {
		Require("BEGIN TRANSACTION");
	}
	void Commit() {
		Require("COMMIT");
	}
	void Rollback() {
		Require("ROLLBACK");
	}

	RdRefreshes &refreshes;
	RdSession *session;
	shared_ptr<RdContext> context;

private:
	void Require(const string &sql) {
		auto result = Run(sql);
		if (result->HasError()) {
			result->error.Throw();
		}
	}
	unique_ptr<RdQueryResult> Run(const string &query) {
		auto result = make_uniq<RdQueryResult>();
		bool records = false;
		auto sql = RdTranslate(refreshes, query, records);
		RdError *error = nullptr;
		context->changed = true;
		auto rows = rd_query(session, RdGive(sql), &error);
		if (error) {
			result->error = RdTakeError(error);
			return result;
		}
		if (records) {
			RdRecordProviderCall(refreshes.test_id, "STALE_KEY");
		}
		auto columns = rd_columns(rows);
		for (size_t i = 0; i < rd_cells(rows); i++) {
			if (i % columns == 0) {
				result->collection.rows.emplace_back();
			}
			RdBytes bytes;
			auto kind = rd_cell(rows, i, &bytes);
			auto text = RdTake(bytes);
			result->collection.rows.back().push_back(kind == 0   ? Value()
			                                         : kind == 1 ? Value(text)
			                                                     : Value::BLOB_RAW(text));
		}
		rd_rows_free(rows);
		return result;
	}
};

struct RdStats {
	string version_tag;
	int64_t file_size;
};

class RdFileHandle {
public:
	RdFileHandle(RdFile *file, string path) : path(std::move(path)), file(file) {
	}
	~RdFileHandle() {
		rd_file_free(file);
	}

	//! Reads at a position, which has to give all bytes.
	void Read(RdQueryContext, void *data, idx_t length, idx_t offset) {
		auto count = RdCall(rd_file_read, Const(), offset, reinterpret_cast<uint8_t *>(data), size_t(length));
		if (count != length) {
			throw IOException("Read %llu of %llu bytes at %llu", count, length, offset);
		}
	}
	//! Reads on from the last position.
	int64_t Read(RdQueryContext, void *data, idx_t length) {
		auto count = RdCall(rd_file_read, Const(), position.load(), reinterpret_cast<uint8_t *>(data), size_t(length));
		position += count;
		return NumericCast<int64_t>(count);
	}
	int64_t Read(void *data, idx_t length) {
		return Read(RdQueryContext(), data, length);
	}
	int64_t Write(RdQueryContext, void *data, idx_t length) {
		RdBytes bytes {reinterpret_cast<const uint8_t *>(data), length};
		auto count = RdCall(rd_file_write, Const(), position.load(), bytes);
		position += count;
		return NumericCast<int64_t>(count);
	}
	void Write(RdQueryContext, void *data, idx_t length, idx_t offset) {
		RdBytes bytes {reinterpret_cast<const uint8_t *>(data), length};
		RdCall(rd_file_write, Const(), offset, bytes);
	}
	int64_t Write(void *data, idx_t length) {
		return Write(RdQueryContext(), data, length);
	}
	void Seek(idx_t offset) {
		position = offset;
	}
	idx_t SeekPosition() const {
		return position;
	}
	void Sync() {
		RdCall(rd_file_sync, Const());
	}
	void Close() {
		RdCall(rd_file_close, Const());
	}
	void AbortWrite() {
		RdCall(rd_file_abort, Const());
	}
	idx_t GetFileSize() {
		return RdCall(rd_file_size, Const());
	}
	string VersionTag() {
		return RdTake(RdCall(rd_file_version, file));
	}
	RdStats Stats() {
		return RdStats {VersionTag(), NumericCast<int64_t>(GetFileSize())};
	}
	bool TryGetNetworkThroughput(NetworkThroughputEstimate &estimate) {
		return rd_file_throughput(file, &estimate.latency_seconds, &estimate.bandwidth_bytes_per_s);
	}
	string GetPath() const {
		return path;
	}

	string path;

private:
	const RdFile *Const() const {
		return file;
	}

	RdFile *file;
	std::atomic<idx_t> position {0};
};

struct RdGlobResult {
	const vector<OpenFileInfo> &GetAllFiles() const {
		return files;
	}
	vector<OpenFileInfo> files;
};

class RdFileSystem {
public:
	explicit RdFileSystem(RdContext &context) : context(context) {
	}
	//! Belongs to the thread, like the reference of the original to its caller.
	static RdFileSystem &GetFileSystem(RdContext &context) {
		static thread_local std::deque<RdFileSystem> systems;
		systems.emplace_back(context);
		return systems.back();
	}

	unique_ptr<RdFileHandle> OpenFile(const string &path, FileOpenFlags flags) {
		uint32_t bits = (flags.OpenForReading() ? 1 : 0) | (flags.OpenForWriting() ? 2 : 0) | (flags.DirectIO() ? 4 : 0);
		return make_uniq<RdFileHandle>(RdCall(rd_file_open, Client(), RdGive(path), bits), path);
	}
	string GetVersionTag(RdFileHandle &handle) {
		return handle.VersionTag();
	}
	vector<OpenFileInfo> Glob(const string &pattern) {
		auto rows = RdCall(rd_glob, Client(), RdGive(pattern));
		vector<OpenFileInfo> result;
		for (size_t i = 0; i < rd_cells(rows); i++) {
			RdBytes bytes;
			rd_cell(rows, i, &bytes);
			result.emplace_back(RdTake(bytes));
		}
		rd_rows_free(rows);
		return result;
	}
	unique_ptr<RdGlobResult> Glob(const string &pattern, FileGlobOptions options, std::nullptr_t) {
		auto result = make_uniq<RdGlobResult>();
		result->files = Glob(pattern);
		if (result->files.empty() && options == FileGlobOptions::DISALLOW_EMPTY) {
			throw IOException("No files found that match the pattern \"%s\"", pattern);
		}
		return result;
	}
	void RemoveFile(const string &path) {
		auto bytes = RdGive(path);
		RdCall(rd_remove, Client(), static_cast<const RdBytes *>(&bytes), size_t(1), false);
	}
	void RemoveFiles(const vector<string> &paths) {
		vector<RdBytes> bytes;
		for (auto &path : paths) {
			bytes.push_back(RdGive(path));
		}
		RdCall(rd_remove, Client(), static_cast<const RdBytes *>(bytes.data()), size_t(bytes.size()), true);
	}

private:
	const RdClient *Client() {
		return &context.Client();
	}

	RdContext &context;
};

} // namespace duckdb

#define DuckDB        RdDuckDB
#define Connection    RdConnection
#define ClientContext RdContext
#define QueryContext  RdQueryContext
#define FileHandle    RdFileHandle
#define FileSystem    RdFileSystem
