// Prints what the ADBC driver reports for statements run in every way a client can run them:
// status, affected rows, errors with their details, streamed rows and what was kept. The
// output of roastedDuck and of the C++ reference must be the same.
#include "duckdb/common/adbc/adbc.h"
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <initializer_list>
#include <string>
extern "C" AdbcStatusCode duckdb_adbc_init(int, void *, AdbcError *);

static AdbcDriver driver {};

struct Error {
	AdbcError value = ADBC_ERROR_INIT;
	~Error() {
		if (value.release) {
			value.release(&value);
		}
	}
	void Print(const char *label, AdbcStatusCode code) {
		printf("  %s: %d", label, code);
		if (code) {
			printf(" [%s]", value.message ? value.message : "");
			for (int i = 0; i < driver.ErrorGetDetailCount(&value); i++) {
				auto detail = driver.ErrorGetDetail(&value, i);
				printf(" %s=%.*s", detail.key, int(detail.value_length), reinterpret_cast<const char *>(detail.value));
			}
		}
		printf("\n");
	}
};

static void Must(AdbcStatusCode code) {
	if (code) {
		fprintf(stderr, "setup failed: %d\n", code);
		exit(1);
	}
}

static void PrintStream(ArrowArrayStream &stream) {
	if (!stream.release) {
		printf("  no stream\n");
		return;
	}
	ArrowSchema schema {};
	int schema_code = stream.get_schema(&stream, &schema);
	printf("  schema: %d", schema_code);
	if (schema.release) {
		for (int64_t i = 0; i < schema.n_children; i++) {
			printf(" %s:%s", schema.children[i]->name, schema.children[i]->format);
		}
		schema.release(&schema);
	}
	int64_t rows = 0;
	int code;
	ArrowArray array {};
	while ((code = stream.get_next(&stream, &array)) == 0 && array.release) {
		rows += array.length;
		array.release(&array);
	}
	auto message = stream.get_last_error(&stream);
	printf("\n  rows: %lld, end: %d [%s]", (long long)rows, code, message ? message : "");
	AdbcStatusCode status = 0;
	if (auto error = driver.ErrorFromArrayStream(&stream, &status)) {
		printf(" status %d", status);
		for (int i = 0; i < driver.ErrorGetDetailCount(error); i++) {
			auto detail = driver.ErrorGetDetail(error, i);
			printf(" %s=%.*s", detail.key, int(detail.value_length), reinterpret_cast<const char *>(detail.value));
		}
	}
	printf("\n");
	stream.release(&stream);
}

struct Session {
	AdbcDatabase database {};
	AdbcConnection connection {};
	Session() {
		Error error;
		Must(driver.DatabaseNew(&database, &error.value));
		Must(driver.DatabaseSetOption(&database, "threads", "2", &error.value));
		Must(driver.DatabaseInit(&database, &error.value));
		Must(driver.ConnectionNew(&connection, &error.value));
		Must(driver.ConnectionInit(&connection, &database, &error.value));
	}
	~Session() {
		Error error;
		driver.ConnectionRelease(&connection, &error.value);
		driver.DatabaseRelease(&database, &error.value);
	}
	// Runs `sql`; with `parameters`, over the rows of that query.
	void Run(const char *sql, bool with_stream, const char *parameters = nullptr, bool print = true) {
		AdbcStatement statement {}, source {};
		Error set, bind, execute, schema_error;
		Must(driver.StatementNew(&connection, &statement, &set.value));
		auto code = driver.StatementSetSqlQuery(&statement, sql, &set.value);
		if (print) {
			set.Print("set", code);
		}
		if (!code && print) {
			ArrowSchema schema {};
			schema_error.Print("schema only", driver.StatementExecuteSchema(&statement, &schema, &schema_error.value));
			if (schema.release) {
				printf("   ");
				for (int64_t i = 0; i < schema.n_children; i++) {
					printf(" %s:%s", schema.children[i]->name, schema.children[i]->format);
				}
				printf("\n");
				schema.release(&schema);
			}
		}
		if (!code && parameters) {
			ArrowArrayStream rows {};
			Must(driver.StatementNew(&connection, &source, &bind.value));
			Must(driver.StatementSetSqlQuery(&source, parameters, &bind.value));
			Must(driver.StatementExecuteQuery(&source, &rows, nullptr, &bind.value));
			Must(driver.StatementBindStream(&statement, &rows, &bind.value));
		}
		if (!code) {
			ArrowArrayStream stream {};
			int64_t affected = -7;
			code = driver.StatementExecuteQuery(&statement, with_stream ? &stream : nullptr, &affected, &execute.value);
			if (print) {
				execute.Print("execute", code);
				printf("  affected: %lld\n", (long long)affected);
				if (!code && with_stream) {
					PrintStream(stream);
				}
			}
			if (stream.release) {
				stream.release(&stream);
			}
			double progress = -1;
			driver.StatementGetOptionDouble(&statement, "adbc.statement.exec.progress", &progress, &execute.value);
			if (print) {
				printf("  complete: %d\n", progress == 1.0);
			}
		}
		if (source.private_data) {
			driver.StatementRelease(&source, &set.value);
		}
		driver.StatementRelease(&statement, &set.value);
	}
	void Do(const char *sql) {
		Run(sql, false, nullptr, false);
	}
	void Autocommit(const char *value) {
		Error error;
		error.Print((std::string("autocommit=") + value).c_str(),
		            driver.ConnectionSetOption(&connection, "adbc.connection.autocommit", value, &error.value));
	}
	void Commit() {
		Error error;
		error.Print("commit", driver.ConnectionCommit(&connection, &error.value));
	}
	void Rollback() {
		Error error;
		error.Print("rollback", driver.ConnectionRollback(&connection, &error.value));
	}
};

// Cases are numbered; `argv` selects those of one shard: its index and the number of shards.
static int case_number = 0, shard = 0, shards = 1;
static bool Selected() {
	return case_number++ % shards == shard;
}

int main(int argc, char **argv) {
	if (argc > 2) {
		shard = atoi(argv[1]);
		shards = atoi(argv[2]);
	}
	Error error;
	Must(duckdb_adbc_init(ADBC_VERSION_1_1_0, &driver, &error.value));
	const char *statements[] = {
	    "SELECT 1 AS a, 'x' AS b",
	    "SELECT i FROM range(5000) r(i)",
	    "SELECT * FROM t WHERE false",
	    "INSERT INTO t VALUES (1), (2)",
	    "INSERT INTO t SELECT range FROM range(3000) RETURNING i",
	    "UPDATE t SET i = i + 1",
	    "UPDATE t SET i = i WHERE false",
	    "DELETE FROM t RETURNING *",
	    "DELETE FROM t",
	    "TRUNCATE t",
	    "MERGE INTO t USING (SELECT 100 AS i) s ON t.i = s.i WHEN NOT MATCHED THEN INSERT VALUES (s.i)",
	    "WITH ins AS (INSERT INTO t VALUES (5), (6) RETURNING i) SELECT * FROM ins",
	    "WITH ins AS (INSERT INTO t VALUES (5), (6)) SELECT 1",
	    "CREATE TABLE u AS SELECT range AS i FROM range(10)",
	    "CREATE TABLE u (i INTEGER)",
	    "CREATE VIEW v AS SELECT 1",
	    "DROP TABLE t",
	    "ALTER TABLE t ADD COLUMN j INTEGER DEFAULT 3",
	    "EXPLAIN SELECT 1",
	    "PRAGMA table_info('t')",
	    "PRAGMA enable_verification",
	    "SHOW TABLES",
	    "DESCRIBE t",
	    "CALL range(3)",
	    "SET threads = 1",
	    "SELECT nextval('s')",
	    "PREPARE p AS SELECT 1",
	    "EXECUTE missing",
	    "VACUUM",
	    "CHECKPOINT",
	    "ATTACH ':memory:' AS other",
	    "USE memory",
	    "BEGIN",
	    "COMMIT",
	    "ROLLBACK",
	    "PIVOT t ON i USING count(*)",
	    "FROM t SELECT i; SELECT 2 AS second",
	    "INSERT INTO t VALUES (8); SELECT count(*) FROM t",
	    "",
	    ";",
	    "-- nothing",
	    "SELEC 1",
	    "SELECT * FROM missing",
	    "SELECT missing FROM t",
	    "SELECT 'x'::INTEGER",
	    "SELECT CASE WHEN i = 50000 THEN error('boom') ELSE i END AS i FROM range(100000) r(i)",
	    "INSERT INTO t VALUES ('x')",
	    "INSERT INTO t SELECT CASE WHEN i = 50000 THEN error('boom') ELSE i END FROM range(100000) r(i)",
	    "INSERT INTO k VALUES (1)",
	    "SELECT ? AS p",
	    "SELECT ?::INTEGER AS p",
	};
	for (auto sql : statements) {
		for (int mode = 0; mode < 4; mode++) {
			if (!Selected()) {
				continue;
			}
			Session session;
			session.Do("CREATE TABLE t (i BIGINT)");
			session.Do("INSERT INTO t VALUES (10), (20)");
			session.Do("CREATE TABLE k (i INTEGER PRIMARY KEY)");
			session.Do("INSERT INTO k VALUES (1)");
			session.Do("CREATE SEQUENCE s");
			bool manual = mode & 1, with_stream = mode & 2;
			printf("== %s | %s | %s\n", sql, manual ? "manual" : "auto", with_stream ? "stream" : "no stream");
			if (manual) {
				session.Autocommit("false");
				session.Do("INSERT INTO t VALUES (30)");
			}
			session.Run(sql, with_stream);
			if (manual) {
				session.Commit();
			}
			session.Run("SELECT i FROM t", true);
		}
	}
	const char *bound[] = {"SELECT ? AS p", "SELECT ?::INTEGER + 1 AS p", "INSERT INTO t VALUES (?)",
	                       "INSERT INTO t VALUES (?) RETURNING i",
	                       "WITH ins AS (INSERT INTO t VALUES (?) RETURNING i) SELECT i FROM ins",
	                       "SELECT ? + ? AS p", "SELECT 1 AS nothing", "SELECT i FROM range(?) r(i)"};
	const char *parameters[] = {"SELECT 42 AS x", "SELECT 42 AS x WHERE false", "SELECT 'text' AS x",
	                            "SELECT range AS x FROM range(3)", "SELECT 1 AS x, 2 AS y"};
	for (auto sql : bound) {
		for (auto rows : parameters) {
			for (int with_stream = 0; with_stream < 2; with_stream++) {
				if (!Selected()) {
					continue;
				}
				Session session;
				session.Do("CREATE TABLE t (i BIGINT)");
				printf("== %s | over %s | %s\n", sql, rows, with_stream ? "stream" : "no stream");
				session.Run(sql, with_stream, rows);
				session.Run("SELECT i FROM t", true);
			}
		}
	}
	// What ends a transaction that failed, and what it reports.
	const char *failures[][2] = {{"SELECT 'x'::INTEGER", nullptr},
	                             {"SELECT * FROM missing", nullptr},
	                             {"SELEC", nullptr},
	                             {"SELECT 'x'::INTEGER", "SELECT 1"},
	                             {"SELECT 'x'::INTEGER", "SELECT 'y'::DATE"},
	                             {"SELECT error('own text')", nullptr},
	                             {"SET errors_as_json = true", "SELECT 'x'::INTEGER"}};
	for (auto &failure : failures) {
		for (int end = 0; end < 3; end++) {
			if (!Selected()) {
				continue;
			}
			Session session;
			printf("== after %s, %s\n", failure[0], failure[1] ? failure[1] : "nothing");
			session.Autocommit("false");
			session.Do("CREATE TABLE t (i BIGINT)");
			for (auto sql : failure) {
				if (sql) {
					session.Do(sql);
				}
			}
			end == 0 ? session.Commit() : end == 1 ? session.Rollback() : session.Autocommit("true");
			session.Run("SELECT 1 AS next", true);
			session.Commit();
			session.Rollback();
		}
	}
	return 0;
}
