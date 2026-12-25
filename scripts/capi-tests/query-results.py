"""Check which statement's result `duckdb_query` returns, and the errors of a pending query.

Runs on any DuckDB C library, so the expectations can be checked against C++ too:
python3 scripts/capi-tests/query-results.py <library>
"""

import argparse
import ctypes as C
from pathlib import Path

from arrow_snapshot import Result

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("library", type=Path)
lib = C.CDLL(str(parser.parse_args().library.resolve()))
ptr, ref = C.c_void_p, C.byref


def fn(name, result, *arguments):
    value = getattr(lib, "duckdb_" + name)
    value.restype, value.argtypes = result, list(arguments)
    return value


query = fn("query", C.c_int, ptr, C.c_char_p, C.POINTER(Result))
result_error = fn("result_error", C.c_char_p, C.POINTER(Result))
row_count = fn("row_count", C.c_uint64, C.POINTER(Result))
value_int64 = fn("value_int64", C.c_int64, C.POINTER(Result), C.c_uint64, C.c_uint64)
return_type = fn("result_return_type", C.c_int, Result)
destroy = fn("destroy_result", None, C.POINTER(Result))
prepare = fn("prepare", C.c_int, ptr, C.c_char_p, C.POINTER(ptr))
pending_prepared = fn("pending_prepared", C.c_int, ptr, C.POINTER(ptr))
execute_task = fn("pending_execute_task", C.c_int, ptr)
execute_pending = fn("execute_pending", C.c_int, ptr, C.POINTER(Result))
destroy_prepare = fn("destroy_prepare", None, C.POINTER(ptr))
destroy_pending = fn("destroy_pending", None, C.POINTER(ptr))

CHANGED_ROWS, NOTHING, QUERY_RESULT = 1, 2, 3
PENDING_READY, PENDING_ERROR = 0, 2

db, con = ptr(), ptr()
assert fn("open", C.c_int, C.c_char_p, C.POINTER(ptr))(None, ref(db)) == 0
assert fn("connect", C.c_int, ptr, C.POINTER(ptr))(db, ref(con)) == 0


def run(sql):
    """The kind of the result, and its values if it has rows of a query."""
    result = Result()
    assert query(con, sql.encode(), ref(result)) == 0, result_error(ref(result))
    kind = return_type(result)
    values = [value_int64(ref(result), 0, row) for row in range(row_count(ref(result)))]
    destroy(ref(result))
    return (kind, values) if kind == QUERY_RESULT else kind


def pending_error(sql, step):
    """The error of executing `sql` as a pending query, stepping through its tasks first."""
    statement, pending, result = ptr(), ptr(), Result()
    assert prepare(con, sql.encode(), ref(statement)) == 0
    pending_prepared(statement, ref(pending))
    while step and execute_task(pending) not in (PENDING_READY, PENDING_ERROR):
        pass
    assert execute_pending(pending, ref(result)) != 0
    error = result_error(ref(result)).decode()
    destroy(ref(result))
    destroy_pending(ref(pending))
    destroy_prepare(ref(statement))
    return error


# The first statement that returns rows wins, even if it returned none.
assert run("SELECT 1; SELECT 2") == (QUERY_RESULT, [1])
assert run("CREATE TABLE t (i INTEGER); INSERT INTO t VALUES (3); SELECT i FROM t; SELECT 4") == (QUERY_RESULT, [3])
assert run("SELECT i FROM t WHERE i > 5; SELECT 6") == (QUERY_RESULT, [])
assert run("SELECT 7; INSERT INTO t VALUES (8)") == (QUERY_RESULT, [7])
# All statements ran.
assert run("SELECT i FROM t ORDER BY i") == (QUERY_RESULT, [3, 8])
# Without one, the last statement's result is returned.
assert run("CREATE TABLE u (i INTEGER); INSERT INTO u VALUES (1)") == CHANGED_ROWS
assert run("INSERT INTO u VALUES (2); DROP TABLE u") == NOTHING

# A pending query fails with the query's own error, whether or not a task ran into it first.
assert run("CREATE TABLE s AS SELECT 'x' AS v FROM range(10)") in (CHANGED_ROWS, NOTHING)
for step in (False, True):
    error = pending_error("SELECT CAST(v AS INTEGER) FROM s", step)
    assert error.startswith("Conversion Error: Could not convert string 'x' to INT32"), error

fn("disconnect", None, C.POINTER(ptr))(ref(con))
fn("close", None, C.POINTER(ptr))(ref(db))
print("ok")
