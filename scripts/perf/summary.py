"""Turns results of `bench.py --out` into the files of the website's benchmark page.

usage: python3 -I scripts/perf/summary.py OUT_DIR RESULT.json...
Writes OUT_DIR/benchmark-results.json (the summary, every query and every timed sample) and
OUT_DIR/all130-queries.csv (one line per query), and prints the page's tables.
"""
import csv
import json
import math
import statistics
import sys
from datetime import datetime, timezone
from pathlib import Path

TIME_LIMIT = 1.25
RSS_LIMIT = 0.6


def geomean(values):
    return math.exp(statistics.fmean(math.log(value) for value in values))


def query_row(run, query, engines):
    cpp, rust = engines["duck"], engines["rust"]
    base = run["interpreter_rss"]
    median = {name: statistics.median(sample["wall"] for sample in engine["samples"])
              for name, engine in (("cpp", cpp), ("rust", rust))}
    row = {
        "suite": run["suite"], "threads": run["threads"], "query": query, "check": engines["check"],
        "cpp_best_seconds": cpp["wall"], "rust_best_seconds": rust["wall"],
        "rust_cpp_best_time_ratio": rust["wall"] / cpp["wall"],
        "cpp_median_seconds": median["cpp"], "rust_median_seconds": median["rust"],
        "rust_cpp_median_time_ratio": median["rust"] / median["cpp"],
        "cpp_cpu_seconds": cpp["cpu"], "rust_cpu_seconds": rust["cpu"],
        "cpp_peak_rss_bytes": cpp["rss"], "rust_peak_rss_bytes": rust["rss"],
        "rust_cpp_whole_rss_ratio": rust["rss"] / cpp["rss"],
        "rust_cpp_adjusted_rss_ratio": max(rust["rss"] - base, 1) / max(cpp["rss"] - base, 1),
        "rust_cpp_rss_delta_bytes": rust["rss"] - cpp["rss"],
    }
    reasons = {
        "best_time_over_1.25": row["rust_cpp_best_time_ratio"] > TIME_LIMIT,
        "median_time_over_1.25": row["rust_cpp_median_time_ratio"] > TIME_LIMIT,
        "adjusted_rss_over_0.6": row["rust_cpp_adjusted_rss_ratio"] > RSS_LIMIT,
        "whole_process_rss_over_0.6": row["rust_cpp_whole_rss_ratio"] > RSS_LIMIT,
    }
    return row | {"cpp_samples": cpp["samples"], "rust_samples": rust["samples"],
                  "outlier_reasons": [reason for reason, holds in reasons.items() if holds]}


def configuration(rows):
    def column(name):
        return [row[name] for row in rows]

    total = {f"{engine}_sum_{kind}_seconds": sum(column(f"{engine}_{kind}_seconds"))
             for kind in ("best", "median") for engine in ("cpp", "rust")}
    return {
        "suite": rows[0]["suite"], "threads": rows[0]["threads"], "queries": len(rows),
        "geomean_rust_cpp_best_time_ratio": geomean(column("rust_cpp_best_time_ratio")),
        "geomean_rust_cpp_median_time_ratio": geomean(column("rust_cpp_median_time_ratio")),
        "geomean_rust_cpp_adjusted_rss_ratio": geomean(column("rust_cpp_adjusted_rss_ratio")),
        "geomean_rust_cpp_whole_rss_ratio": geomean(column("rust_cpp_whole_rss_ratio")),
        **total,
        "rust_cpp_sum_best_ratio": total["rust_sum_best_seconds"] / total["cpp_sum_best_seconds"],
        "rust_cpp_sum_median_ratio": total["rust_sum_median_seconds"] / total["cpp_sum_median_seconds"],
        "max_cpp_rss_bytes": max(column("cpp_peak_rss_bytes")),
        "max_rust_rss_bytes": max(column("rust_peak_rss_bytes")),
    }


def main():
    out, *paths = map(Path, sys.argv[1:])
    if not paths:
        sys.exit(__doc__)
    rows, configurations = [], []
    for path in paths:
        run = json.loads(path.read_text())
        part = [query_row(run, query, engines) for query, engines in run["rows"].items()]
        rows += part
        configurations.append(configuration(part))
    summary = {
        "all_results_verified": all(row["check"].startswith("ok") for row in rows),
        "queries": len(rows),
        "configurations": configurations,
        "outliers": [row for row in rows if row["outlier_reasons"]],
        "all_query_rows": rows,
        "thresholds": f"Outliers: best or median time over {TIME_LIMIT} times DuckDB's, or adjusted or "
                      f"whole-process peak RSS over {RSS_LIMIT} times DuckDB's.",
        "utc": datetime.now(timezone.utc).isoformat(),
    }
    (out / "benchmark-results.json").write_text(json.dumps(summary, indent=1) + "\n")
    with open(out / "all130-queries.csv", "w", newline="") as file:
        fields = [name for name in rows[0] if name not in ("cpp_samples", "rust_samples", "outlier_reasons")]
        writer = csv.DictWriter(file, fields, extrasaction="ignore", lineterminator="\n")
        writer.writeheader()
        writer.writerows(rows)

    print(f"verified: {summary['all_results_verified']}; {len(rows)} queries, {len(summary['outliers'])} outliers")
    for c in configurations:
        print(f"| {c['suite']} / {c['threads']} | {c['geomean_rust_cpp_best_time_ratio']:.3f} "
              f"| {c['geomean_rust_cpp_whole_rss_ratio']:.3f} | {c['rust_cpp_sum_best_ratio']:.3f} | peaks "
              f"{c['max_cpp_rss_bytes'] / 1e9:.3f} / {c['max_rust_rss_bytes'] / 1e9:.3f} GB")
    for row in sorted(rows, key=lambda row: -row["rust_cpp_best_time_ratio"])[:12]:
        print(f"  {row['suite']} {row['threads']} {row['query']}: {row['cpp_best_seconds']:.3f} "
              f"{row['rust_best_seconds']:.3f} s, {row['rust_cpp_best_time_ratio']:.2f}x")


if __name__ == "__main__":
    main()
