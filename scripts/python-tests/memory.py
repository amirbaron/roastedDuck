"""Peak memory of a process that does one thing, and the time to import, with two installed clients.

Usage: memory.py CPP_PYTHON RUST_PYTHON [case names]
"""

import resource
import subprocess
import sys
import time

CASES = {
    "connect": "",
    "fetchall": "con.sql('FROM t').fetchall()",
    "fetchnumpy": "con.sql('FROM t').fetchnumpy()",
    "df": "con.sql('FROM t').df()",
    "arrow": "con.sql('FROM t').to_arrow_table()",
    "polars": "con.sql('FROM t').pl()",
    "arrow_reader": "sum(batch.num_rows for batch in con.sql('FROM t').to_arrow_reader())",
    "scan_pandas": "frame = con.sql('FROM t').df(); con.sql('SELECT c, sum(b), max(s) FROM frame GROUP BY c').fetchall()",
    "scan_arrow": "rows = con.sql('FROM t').to_arrow_table(); con.sql('SELECT c, max(s) FROM rows GROUP BY c').fetchall()",
    "udf": "con.create_function('f', lambda x: x + 1, ['BIGINT'], 'BIGINT'); con.sql('SELECT sum(f(a)) FROM t').fetchall()",
    "small_queries": "[con.execute('SELECT 42').fetchall() for _ in range(20000)]",
    "appender": """con.execute('CREATE TABLE w(a INTEGER, b DOUBLE, s VARCHAR)')
with con.appender('w') as target:
    for i in range(500000): target.append_row(i, 1.5, 'hello')""",
}
TABLE = "SELECT i AS a, i * 0.5::DOUBLE AS b, (i % 100)::INTEGER AS c, 'name_' || (i % 1000) AS s FROM range(3000000) r(i)"


def measure(name):
    import duckdb

    con = duckdb.connect(config={"threads": 4, "memory_limit": "4GB"})
    if name != "connect":
        con.execute(f"CREATE TABLE t AS {TABLE}")
    exec(CASES[name], {"con": con})
    scale = 2**20 if sys.platform == "darwin" else 2**10
    print(resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / scale)


def import_time(python):
    def best(code):
        times = []
        for _ in range(15):
            started = time.perf_counter()
            subprocess.run([python, "-P", "-c", code], check=True)
            times.append(time.perf_counter() - started)
        return min(times)

    return (best("import duckdb") - best("pass")) * 1000


def main():
    pythons = sys.argv[1:3]
    print(f"{'case':16}{'cpp':>10}{'rust':>10}")
    for name in sys.argv[3:] or CASES:
        peaks = [
            float(subprocess.run([python, "-P", __file__, "--measure", name], capture_output=True, text=True, check=True).stdout)
            for python in pythons
        ]
        print(f"{name:16}{peaks[0]:10.0f}{peaks[1]:10.0f}  MiB")
    if len(sys.argv) == 3:
        times = [import_time(python) for python in pythons]
        print(f"{'import':16}{times[0]:10.1f}{times[1]:10.1f}  ms")


if sys.argv[1] == "--measure":
    measure(sys.argv[2])
else:
    main()
