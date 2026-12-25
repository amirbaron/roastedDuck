#!/usr/bin/env python3
"""File-format performance of roastedDuck against C++ DuckDB 2.0.1, through the two CLIs.

Each case runs in a fresh process per engine, the engines alternating (C++, roastedDuck, C++,
...), one process at a time; the time is the CLI's `.timer` of the measured statement (setup
statements are not timed) and the peak RSS is `/usr/bin/time -l`'s. The report gives the
median of the timed runs.

    scripts/format-tests/bench.py prepare --dir DIR     # data written by C++ (a few GB)
    scripts/format-tests/bench.py run --dir DIR [--reps 5] [--cases a,b] [--out results.json]

Env: CPP_CLI, RD_CLI as for run.sh; BEFORE_CLI (optional: an older roastedDuck, measured as
"before"); MEMORY_LIMIT (default 4GB).
"""
import argparse
import json
import os
import re
import statistics
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
CPP_CLI = os.environ.get(
    "CPP_CLI",
    "/Users/amirbaron/conductor/workspaces/duckdb-rust/montreal/.context/artifacts/duckdb-src/duckdb-2.0.1/build/release/duckdb",
)
RD_CLI = os.environ.get(
    "RD_CLI", os.path.join(os.environ.get("CARGO_TARGET_DIR", os.path.join(ROOT, "target")), "release", "roastedDuck")
)
MEMORY_LIMIT = os.environ.get("MEMORY_LIMIT", "4GB")
BEFORE_CLI = os.environ.get("BEFORE_CLI")
ENGINES = ["cpp"] + (["before"] if BEFORE_CLI else []) + ["rust"]

PREPARE = """
SET threads = 8;
CALL dbgen(sf = 1);
COPY lineitem TO '@DIR@/lineitem.parquet';
COPY (SELECT * FROM lineitem) TO '@DIR@/tpch/lineitem.parquet';
COPY orders TO '@DIR@/tpch/orders.parquet';
COPY customer TO '@DIR@/tpch/customer.parquet';
COPY part TO '@DIR@/tpch/part.parquet';
COPY partsupp TO '@DIR@/tpch/partsupp.parquet';
COPY supplier TO '@DIR@/tpch/supplier.parquet';
COPY nation TO '@DIR@/tpch/nation.parquet';
COPY region TO '@DIR@/tpch/region.parquet';
CREATE TABLE csv10m AS SELECT i AS id, i * 0.25 AS d, 'name_' || (i % 1000) AS s,
    DATE '2000-01-01' + (i % 9000)::INTEGER AS dt, i % 2 = 0 AS b,
    TIMESTAMP '2020-01-01' + to_seconds(i) AS ts FROM range(10000000) r(i);
COPY csv10m TO '@DIR@/csv10m.csv';
COPY (SELECT id, d, s, dt, b FROM csv10m LIMIT 2000000) TO '@DIR@/json2m.json';
CREATE TABLE vu AS SELECT {'id': i, 'name': 'n' || (i % 10), 'val': i * 0.5}::VARIANT AS v FROM range(10000000) r(i);
COPY vu TO '@DIR@/variant_shredded.parquet';
"""

TPCH_VIEWS = "".join(
    f"CREATE VIEW {t} AS FROM '@DIR@/tpch/{t}.parquet';"
    for t in ("lineitem", "orders", "customer", "part", "partsupp", "supplier", "nation", "region")
)

# name -> (setup, measured statement); @OUT@ is a scratch file of the run
CASES = {
    "parquet_write_lineitem": ("CREATE TEMP TABLE l AS FROM '@DIR@/lineitem.parquet';",
                               "COPY l TO '@OUT@.parquet';"),
    "parquet_read_lineitem": ("", "SELECT sum(hash(COLUMNS(*))) FROM '@DIR@/lineitem.parquet';"),
    "parquet_read_lineitem_filter": ("", "SELECT count(*), sum(l_extendedprice) FROM '@DIR@/lineitem.parquet' "
                                         "WHERE l_shipdate BETWEEN DATE '1995-01-01' AND DATE '1995-01-31';"),
    "csv_read_10m": ("", "SELECT sum(hash(COLUMNS(*))) FROM '@DIR@/csv10m.csv';"),
    "csv_write_10m": ("CREATE TEMP TABLE c AS FROM '@DIR@/csv10m.csv';", "COPY c TO '@OUT@.csv';"),
    "json_read_2m": ("", "SELECT sum(hash(COLUMNS(*))) FROM '@DIR@/json2m.json';"),
    "variant_parquet_write": ("CREATE TEMP TABLE vu AS FROM '@DIR@/variant_shredded.parquet';",
                              "COPY vu TO '@OUT@.parquet';"),
    "variant_parquet_read": ("", "SELECT sum(v.id::BIGINT), count(DISTINCT v.name::VARCHAR) "
                                 "FROM '@DIR@/variant_shredded.parquet';"),
}


def tpch_cases():
    ref = os.path.dirname(os.path.dirname(os.path.dirname(CPP_CLI)))
    out = {}
    for i in range(1, 23):
        path = os.path.join(ref, "extension/tpch/dbgen/queries", f"q{i:02d}.sql")
        sql = " ".join(line.split("--")[0].strip() for line in open(path).read().splitlines()).strip()
        out[f"tpch_parquet_q{i:02d}"] = (TPCH_VIEWS, sql if sql.endswith(";") else sql + ";")
    return out


def run_once(engine, setup, statement, data_dir, scratch):
    cli = {"cpp": [CPP_CLI, "-no-agent"], "before": [BEFORE_CLI], "rust": [RD_CLI]}[engine]
    tmp = os.path.join(scratch, "tmp")
    os.makedirs(tmp, exist_ok=True)
    out_file = os.path.join(scratch, "out")
    sql = (
        f"SET memory_limit = '{MEMORY_LIMIT}'; SET temp_directory = '{tmp}'; "
        f"SET max_temp_directory_size = '20GB';\n"
        + setup.replace("@DIR@", data_dir).replace("@OUT@", out_file)
        + "\n.timer on\n"
        + statement.replace("@DIR@", data_dir).replace("@OUT@", out_file)
        + "\n"
    )
    proc = subprocess.run(["/usr/bin/time", "-l", "nice", "-n", "19"] + cli + ["-csv"],
                          input=sql.encode(), capture_output=True)
    text = proc.stdout.decode("utf-8", "replace")
    err = proc.stderr.decode("utf-8", "replace")
    times = re.findall(r"Run Time \(s\): real ([0-9.]+)", text)
    rss = re.search(r"(\d+)\s+maximum resident set size", err)
    for name in os.listdir(scratch):
        if name.startswith("out"):
            os.remove(os.path.join(scratch, name))
    if not times or "Error" in text:
        raise RuntimeError(f"{engine} failed: {text[-2000:]} {err[-500:]}")
    return float(times[-1]), int(rss.group(1)) if rss else 0


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("mode", choices=["prepare", "run"])
    parser.add_argument("--dir", required=True)
    parser.add_argument("--reps", type=int, default=5)
    parser.add_argument("--cases", default=None)
    parser.add_argument("--out", default=None)
    args = parser.parse_args()
    data_dir = os.path.abspath(args.dir)
    scratch = os.path.join(data_dir, "scratch")
    os.makedirs(scratch, exist_ok=True)
    if args.mode == "prepare":
        os.makedirs(os.path.join(data_dir, "tpch"), exist_ok=True)
        sql = (f"SET memory_limit = '{MEMORY_LIMIT}'; SET temp_directory = '{scratch}/tmp'; "
               f"SET max_temp_directory_size = '20GB';\n" + PREPARE.replace("@DIR@", data_dir))
        proc = subprocess.run(["nice", "-n", "19", CPP_CLI, "-no-agent"], input=sql.encode(), capture_output=True)
        print((proc.stdout + proc.stderr).decode()[-3000:])
        return proc.returncode
    cases = dict(CASES)
    cases.update(tpch_cases())
    names = args.cases.split(",") if args.cases else list(cases)
    results = {}
    for name in names:
        setup, statement = cases[name]
        runs = {engine: [] for engine in ENGINES}
        for _ in range(args.reps):
            for engine in ENGINES:
                runs[engine].append(run_once(engine, setup, statement, data_dir, scratch))
        row = {}
        for engine, values in runs.items():
            row[engine] = {
                "median_s": statistics.median(t for t, _ in values),
                "peak_rss_mib": max(r for _, r in values) / (1024 * 1024),
                "times": [t for t, _ in values],
            }
        row["ratio"] = row["rust"]["median_s"] / max(row["cpp"]["median_s"], 1e-9)
        results[name] = row
        before = f"  before {row['before']['median_s']:8.3f} s" if "before" in row else ""
        print(f"{name:32} C++ {row['cpp']['median_s']:8.3f} s{before}  roastedDuck {row['rust']['median_s']:8.3f} s  "
              f"x{row['ratio']:6.2f}  RSS {row['cpp']['peak_rss_mib']:7.0f} / {row['rust']['peak_rss_mib']:7.0f} MiB",
              flush=True)
    if args.out:
        with open(args.out, "w") as f:
            json.dump(results, f, indent=1)
    return 0


if __name__ == "__main__":
    sys.exit(main())
