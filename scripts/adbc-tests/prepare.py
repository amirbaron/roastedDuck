"""Adapt private test helpers without dropping any upstream cases or checks."""

import hashlib
import pathlib
import re
import sys

source, out = map(pathlib.Path, sys.argv[1:])
digest = hashlib.sha256(source.read_bytes()).hexdigest()
pins = {
    "a84d79c5f0b9174f6f750eabf4868e5fcce4cf5ba54bcbbeb50a2923d4a0d1fd": ("1.5.6", 64),
    "5dae485ee8271858dd1cf6cf48304d2fa6ada2eb694b10d57143e9c52941ea37": ("2.0.1", 105),
}
if digest not in pins:
    raise SystemExit(f"Unrecognized DuckDB ADBC test source {digest}")
version, expected = pins[digest]
text = source.read_text()
cases = re.compile(r"^TEST_CASE\(.*", re.M)
checks = re.compile(r"\b(?:REQUIRE|CHECK)(?:_[A-Z]+)*\s*\(")
original_cases = cases.findall(text)
assert len(original_cases) == expected
original_checks = checks.findall(text)

start = text.index("\tbool QueryAndCheck(const string &query) {")
end = text.index("\n\tArrowArrayStream &QueryArrow(", start)
text = text[:start] + """	bool QueryAndCheck(const string &query) {
		QueryArrow(query);
		return NativeArrowComparison(&adbc_database, &adbc_connection, query, arrow_stream);
	}

	unique_ptr<MaterializedQueryResult> Query(const string &query) {
		return NativeQuery(&adbc_connection, query);
	}
""" + text[end:]


def replace_once(old, new):
    global text
    if text.count(old) != 1:
        raise SystemExit(f"Expected exactly one helper in DuckDB {version}: {old}")
    text = text.replace(old, new)


replace_once(
    """	auto conn_wrapper = static_cast<DuckDBAdbcConnectionWrapper *>(adbc_connection.private_data);
	auto cconn = reinterpret_cast<Connection *>(conn_wrapper->connection);

	REQUIRE(!cconn->IsAutoCommit());""",
    "\tREQUIRE(!NativeIsAutoCommit(&adbc_connection));",
)
if version == "2.0.1":
    observer = "\tNativeObserver observer(&db.adbc_database, &db.adbc_connection);"
    replace_once(
        """	auto conn_wrapper = static_cast<DuckDBAdbcConnectionWrapper *>(db.adbc_connection.private_data);
	Connection observer(*reinterpret_cast<Connection *>(conn_wrapper->connection)->context->db);""",
        observer,
    )
    replace_once(
        """	auto conn_wrapper = static_cast<DuckDBAdbcConnectionWrapper *>(db.adbc_connection.private_data);
	auto &conn = *reinterpret_cast<Connection *>(conn_wrapper->connection);
	Connection observer(*conn.context->db);""",
        observer,
    )
    replace_once("conn.HasActiveTransaction()", "NativeHasActiveTransaction(&db.adbc_connection)")

text = text.replace("InitializeADBCError", "HarnessInitializeADBCError")
assert cases.findall(text) == original_cases
assert checks.findall(text) == original_checks
if not out.exists() or out.read_text() != text:
    out.write_text(text)
print(f"upstream_sha256={digest}")
print(f"adapted_sha256={hashlib.sha256(out.read_bytes()).hexdigest()}")
print(f"duckdb={version} test_cases={len(original_cases)} assertion_sites={len(original_checks)}")
