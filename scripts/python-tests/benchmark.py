"""Times what upstream's benchmarks do not have, with two installed clients.

Usage: benchmark.py CPP_PYTHON RUST_PYTHON [case names]

Upstream's own are in `benchmarks` of its checkout. Each case runs for a second, twice with each
client in turn, and its best time counts. Nothing else should run on the machine.
"""

import subprocess
import sys
import time

ROWS = 1_000_000


def cases():
    import datetime

    import duckdb
    import numpy as np
    import pandas as pd
    import polars as pl
    import pyarrow as pa

    con = duckdb.connect(config={"threads": 4, "memory_limit": "4GB"})
    codes = np.random.default_rng(1).integers(0, 100, ROWS)
    frame = pd.DataFrame({"a": np.arange(ROWS), "b": np.random.default_rng(2).random(ROWS), "c": codes})
    frame["s"] = ("name_" + frame.c.astype(str)).astype(object)
    con.register("pandas_frame", frame)
    con.register("arrow_table", pa.Table.from_pandas(frame))
    con.register("polars_frame", pl.from_pandas(frame))
    con.execute("CREATE TABLE t AS SELECT * FROM pandas_frame")
    con.execute("CREATE TABLE kv(k INTEGER PRIMARY KEY, v VARCHAR)")
    con.execute("INSERT INTO kv SELECT i, 'v' || i FROM range(100000) r(i)")
    con.execute("CREATE TABLE written(a INTEGER, b DOUBLE, s VARCHAR, d DATE)")
    day = datetime.date(2024, 1, 2)
    small = pd.DataFrame({"a": range(1000), "b": [1.5] * 1000, "s": ["x"] * 1000, "d": [day] * 1000})
    rows = [(i, i * 1.5, f"s{i}", day) for i in range(5000)]

    def query(sql):
        return lambda: con.sql(sql).fetchall()

    def repeated(sql, values=lambda i: None, count=1000):
        def run():
            for i in range(count):
                con.execute(sql, values(i)).fetchall()

        return run

    def append_frame():
        con.execute("DELETE FROM written")
        con.append("written", small)

    def appender():
        con.execute("DELETE FROM written")
        with con.appender("written") as target:
            for row in rows:
                target.append_row(*row)

    def executemany():
        con.execute("DELETE FROM written")
        con.executemany("INSERT INTO written VALUES (?, ?, ?, ?)", rows)

    def chain(length):
        relation = con.table("t")
        for i in range(length):
            relation = relation.filter(f"a > {i}").project("a, b, c, s")
        return relation

    whole = "SELECT a, b, c, s FROM t"
    found = {
        "append_frame_1000": append_frame,
        "appender_5000": appender,
        "executemany_5000": executemany,
        "constant_x1000": repeated("SELECT 1"),
        "parameter_x1000": repeated("SELECT ?::INTEGER + 1", lambda i: [i]),
        "point_lookup_x1000": repeated("SELECT v FROM kv WHERE k = ?", lambda i: [i * 7]),
        "small_group_x200": repeated("SELECT k % 3, count(*) FROM kv WHERE k < 100 GROUP BY 1", count=200),
        "relation_chain_built": lambda: chain(30).columns,
        "relation_chain_run": lambda: chain(10).aggregate("c, sum(b)", "c").order("c").limit(5).fetchall(),
        "fetchall": lambda: con.sql(whole).fetchall(),
        "fetchnumpy": lambda: con.sql(whole).fetchnumpy(),
        "df": lambda: con.sql(whole).df(),
        "arrow": lambda: con.sql(whole).to_arrow_table(),
        "polars": lambda: con.sql(whole).pl(),
        "polars_lazy_filter": lambda: con.sql("FROM t").pl(lazy=True).filter(pl.col("a") > 900_000).select("b").collect(),
        "repr": lambda: repr(con.sql("FROM t")),
    }
    for source in ("pandas_frame", "arrow_table", "polars_frame"):
        found[f"{source}_filter_number"] = query(f"SELECT sum(b) FROM {source} WHERE a > 900000")
        found[f"{source}_filter_text"] = query(f"SELECT count(*) FROM {source} WHERE s = 'name_7'")
        found[f"{source}_group"] = query(f"SELECT c, sum(b) FROM {source} GROUP BY c")
    return found


def measure(wanted):
    for name, run in cases().items():
        if wanted and name not in wanted:
            continue
        run()
        best, end = float("inf"), time.perf_counter() + 1
        while time.perf_counter() < end:
            started = time.perf_counter()
            run()
            best = min(best, time.perf_counter() - started)
        print(name, best * 1000, flush=True)


def main():
    best = {}
    for _ in range(2):
        for engine, python in enumerate(sys.argv[1:3]):
            command = [python, "-P", __file__, "--measure", *sys.argv[3:]]
            for line in subprocess.run(command, capture_output=True, text=True, check=True).stdout.splitlines():
                name, milliseconds = line.split()
                times = best.setdefault(name, [float("inf"), float("inf")])
                times[engine] = min(times[engine], float(milliseconds))
    print(f"{'case':28}{'cpp ms':>10}{'rust ms':>10}{'rust/cpp':>10}")
    for name, (cpp, rust) in best.items():
        print(f"{name:28}{cpp:10.3f}{rust:10.3f}{rust / cpp:10.2f}")


if sys.argv[1] == "--measure":
    measure(sys.argv[2:])
else:
    main()
