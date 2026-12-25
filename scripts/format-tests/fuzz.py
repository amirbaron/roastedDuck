#!/usr/bin/env python3
"""Corruption fuzzing of roastedDuck's Parquet, CSV and JSON readers.

Writes small seed files with the CLI, then reads deterministically corrupted copies of them
(flipped bytes, zeroed and duplicated ranges, truncations, a corrupted Parquet footer) with
queries that scan, filter and read the metadata. A reader may report any error; it must never
crash (a signal, a Rust panic) or report an internal error.

Usage: scripts/format-tests/fuzz.py [--cases N] [--seed S] [--cli PATH] [--out DIR]
Every case runs in its own process, one at a time, with a memory limit and a timeout.
"""
import argparse
import os
import random
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))

SEEDS = """
SET threads = 1;
CREATE TABLE t AS SELECT i::INTEGER AS id, i::BIGINT * 7919 AS big, (i % 13)::VARCHAR || 'v' AS s,
    CASE WHEN i % 4 = 0 THEN NULL ELSE i * 0.25 END AS d, DATE '2020-01-01' + (i % 50)::INTEGER AS dt,
    [i, i + 1] AS l, {'a': i, 'b': 'x' || (i % 3)} AS st, (i % 2 = 0) AS b,
    (i * 1.5)::DECIMAL(12, 2) AS dec, INTERVAL (i % 9) DAY AS iv
FROM range(3000) r(i);
COPY t TO '@DIR@/snappy.parquet' (ROW_GROUP_SIZE 1000);
COPY t TO '@DIR@/zstd.parquet' (COMPRESSION zstd, PARQUET_VERSION v2);
COPY t TO '@DIR@/gzip.parquet' (COMPRESSION gzip, DATA_PAGE_SIZE_LIMIT 2048);
COPY t TO '@DIR@/lz4.parquet' (COMPRESSION lz4_raw, DICTIONARY_SIZE_LIMIT 1);
COPY t TO '@DIR@/brotli.parquet' (COMPRESSION brotli);
COPY (SELECT id, s, iv FROM t) TO '@DIR@/bloom.parquet' (ROW_GROUP_SIZE 500);
COPY (SELECT {'a': id, 'b': s, 'c': [id]}::VARIANT AS v, id FROM t) TO '@DIR@/variant.parquet';
COPY (SELECT id, s, d, dt, b, dec FROM t) TO '@DIR@/plain.csv';
COPY (SELECT id, s || '"q,' AS s, d FROM t) TO '@DIR@/quoted.csv' (DELIMITER ';');
COPY (SELECT id, s, d FROM t) TO '@DIR@/multibyte.csv' (DELIMITER '||', HEADER false);
COPY (SELECT id, s, d FROM t) TO '@DIR@/gzip.csv.gz' (COMPRESSION gzip);
COPY (SELECT id, s, l, st FROM t) TO '@DIR@/records.json';
COPY (SELECT id, s, l, st FROM t) TO '@DIR@/array.json' (ARRAY true);
"""

QUERIES = {
    "parquet": [
        "SELECT count(*), sum(hash(columns(*))) FROM read_parquet('{f}');",
        "SELECT * FROM read_parquet('{f}') WHERE id BETWEEN 100 AND 2200 ORDER BY ALL LIMIT 5;",
        "SELECT count(*) FROM read_parquet('{f}') WHERE s = '3v';",
        "SELECT count(*) FROM parquet_metadata('{f}');",
        "SELECT count(*) FROM parquet_schema('{f}');",
        "SELECT count(*) FROM parquet_file_metadata('{f}');",
        "SELECT count(*) FROM parquet_bloom_probe('{f}', 's', '3v');",
        "SELECT count(*) FROM read_parquet('{f}', utf8_validation = 'replace');",
    ],
    "csv": [
        "SELECT count(*), sum(hash(columns(*))) FROM read_csv('{f}');",
        "SELECT count(*) FROM read_csv('{f}', ignore_errors = true, null_padding = true);",
        "SELECT count(*) FROM read_csv('{f}', all_varchar = true, strict_mode = false);",
        "SELECT * FROM sniff_csv('{f}');",
        "SELECT count(*) FROM read_csv('{f}', store_rejects = true);",
        "SELECT count(*) FROM read_csv('{f}', buffer_size = 4096, parallel = true);",
    ],
    "json": [
        "SELECT count(*), sum(hash(columns(*))) FROM read_json('{f}');",
        "SELECT count(*) FROM read_json('{f}', ignore_errors = true);",
        "SELECT count(*) FROM read_json_objects('{f}', format = 'auto');",
        "SELECT count(*) FROM read_ndjson('{f}', ignore_errors = true);",
    ],
}


def kind_of(name):
    if name.endswith(".parquet"):
        return "parquet"
    if ".csv" in name:
        return "csv"
    return "json"


def run_cli(cli, sql, timeout, tmp):
    preamble = (
        f"SET memory_limit = '2GB'; SET temp_directory = '{tmp}'; SET max_temp_directory_size = '2GB';\n"
    )
    try:
        proc = subprocess.run(
            ["nice", "-n", "19", cli],
            input=(preamble + sql).encode(),
            capture_output=True,
            timeout=timeout,
        )
    except subprocess.TimeoutExpired:
        return "timeout", ""
    out = (proc.stdout + proc.stderr).decode("utf-8", "replace")
    if proc.returncode < 0 or "panicked" in out or "RUST_BACKTRACE" in out:
        return "crash", out
    if "INTERNAL Error" in out:
        return "internal", out
    if "Error" in out:
        return "error", out
    return "ok", out


def mutate(data, rng, kind):
    data = bytearray(data)
    if not data:
        return bytes(data), "empty"
    choice = rng.randrange(7)
    n = len(data)
    if choice == 0:
        count = rng.randint(1, 8)
        for _ in range(count):
            data[rng.randrange(n)] ^= 1 << rng.randrange(8)
        return bytes(data), f"flip {count} bits"
    if choice == 1:
        count = rng.randint(1, 16)
        for _ in range(count):
            data[rng.randrange(n)] = rng.randrange(256)
        return bytes(data), f"set {count} bytes"
    if choice == 2:
        start = rng.randrange(n)
        length = rng.randint(1, min(256, n - start))
        data[start:start + length] = bytes(length)
        return bytes(data), f"zero {length} at {start}"
    if choice == 3:
        cut = rng.randrange(n)
        return bytes(data[:cut]), f"truncate to {cut}"
    if choice == 4 and kind == "parquet" and n > 16:
        # the footer: the Thrift metadata and its length before the magic
        footer = int.from_bytes(data[n - 8:n - 4], "little")
        start = max(0, n - 8 - footer)
        count = rng.randint(1, 6)
        for _ in range(count):
            data[rng.randrange(start, n - 8)] = rng.randrange(256)
        return bytes(data), f"footer {count} bytes"
    if choice == 5:
        start = rng.randrange(n)
        length = rng.randint(1, min(512, n - start))
        data[start:start] = data[start:start + length]
        return bytes(data), f"duplicate {length} at {start}"
    # a length-like value: a 4-byte little-endian integer set to an extreme
    pos = rng.randrange(max(1, n - 4))
    value = rng.choice([0, 1, 0x7FFFFFFF, 0xFFFFFFFF, 0x80000000, n * 4])
    data[pos:pos + 4] = value.to_bytes(4, "little")
    return bytes(data), f"int32 {value:#x} at {pos}"


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--cases", type=int, default=300)
    parser.add_argument("--seed", type=int, default=20261218)
    parser.add_argument("--cli", default=os.path.join(
        os.environ.get("CARGO_TARGET_DIR", os.path.join(ROOT, "target")), "release", "roastedDuck"))
    parser.add_argument("--out", default=None)
    parser.add_argument("--timeout", type=int, default=30)
    args = parser.parse_args()
    out = args.out or tempfile.mkdtemp(prefix="format-fuzz-")
    seeds = os.path.join(out, "seeds")
    cases = os.path.join(out, "cases")
    tmp = os.path.join(out, "tmp")
    for d in (seeds, cases, tmp):
        os.makedirs(d, exist_ok=True)
    status, text = run_cli(args.cli, SEEDS.replace("@DIR@", seeds), 300, tmp)
    if status != "ok":
        print("writing the seed files failed:", status, text[:2000])
        return 2
    files = sorted(os.listdir(seeds))
    rng = random.Random(args.seed)
    totals = {}
    bad = []
    for case in range(args.cases):
        name = files[case % len(files)]
        kind = kind_of(name)
        with open(os.path.join(seeds, name), "rb") as f:
            data = f.read()
        mutated, how = mutate(data, rng, kind)
        path = os.path.join(cases, f"{case:05d}_{name}")
        with open(path, "wb") as f:
            f.write(mutated)
        sql = "\n".join(q.format(f=path) for q in QUERIES[kind])
        status, text = run_cli(args.cli, sql, args.timeout, tmp)
        totals[(kind, status)] = totals.get((kind, status), 0) + 1
        if status in ("crash", "internal", "timeout"):
            bad.append((path, how, status, text))
        else:
            os.remove(path)
    shutil.rmtree(tmp, ignore_errors=True)
    print(f"cases: {args.cases} (seed {args.seed}), files in {out}")
    for kind in ("parquet", "csv", "json"):
        row = {s: totals.get((kind, s), 0) for s in ("ok", "error", "internal", "crash", "timeout")}
        print(f"{kind:8} " + "  ".join(f"{s}={n}" for s, n in row.items()))
    for path, how, status, text in bad:
        print(f"{status}: {os.path.basename(path)} ({how})")
        for line in text.splitlines():
            if "panicked" in line or "INTERNAL" in line or "Error" in line:
                print("    " + line[:300])
                break
    return 1 if any(status in ("crash", "internal") for _, _, status, _ in bad) else 0


if __name__ == "__main__":
    sys.exit(main())
