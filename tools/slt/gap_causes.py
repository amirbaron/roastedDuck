#!/usr/bin/env python3
"""Groups the Rust non-passing files of a corpus run by cause.

Usage: tools/slt/gap_causes.py <rust.jsonl> <cpp.jsonl> <duckdb root> <out.json>

Only files the C++ reference passes are engine gaps; a file counts as passing when Rust passes it
or both engines skip it for the same reason. Each gap file gets one cause, derived from the first
failure the runner reported (the runner stops at the first failing record). Writes a JSON summary
and prints a digest.
"""
import collections
import json
import re
import sys


def load(path):
    rows = {}
    for line in open(path):
        if line.strip():
            row = json.loads(line)
            rows[row["file"]] = row
    return rows


def group_of(file):
    parts = file.split("/")
    if len(parts) > 2 and parts[1] == "sql":
        return "/".join(parts[:3])
    return "/".join(parts[:2])


def first_line(text):
    for line in text.split("\n"):
        if line.strip():
            return line.strip()
    return ""


def error_kind(error):
    match = re.match(r"(?:<!?REGEX>:)?\W*([A-Za-z ]+? Error)", error)
    return match.group(1) if match else None


FUNCTION_RE = re.compile(
    r'Catalog Error: (?:Scalar|Table|Aggregate|Pragma|Macro|Copy|Window)? ?Function with name "?([^" ]+?)"? does not exist'
)
SETTING_RE = re.compile(r'unrecognized configuration parameter "([^"]+)"')
SYNTAX_RE = re.compile(r'Parser Error: syntax error at (?:or near "(.*?)"|end of input)')
TYPE_RE = re.compile(r'Catalog Error: Type with name "?([^" ]+?)"? does not exist')
VERSION_RE = re.compile(r"The version string '(v[0-9.]+)' is not a known DuckDB version")
STORAGE_RE = re.compile(r"Trying to read a database file with version number (\d+)")
PARAMETER_RE = re.compile(r'Invalid named parameter "([^"]+)"')

# Causes whose name says what is missing in roastedDuck; an expected-error record whose actual
# error is one of these is attributed to the missing piece, not to the message text.
SPECIFIC = (
    "unknown setting",
    "unknown function",
    "unknown type",
    "unknown named parameter",
    "parser rejects 2.0 syntax",
    "2.0 storage format not readable",
    "2.0 version strings unknown",
    "not implemented",
)


def classify_error(error):
    """Cause of an error the Rust engine raised."""
    head = first_line(error)
    if m := SETTING_RE.search(head):
        return "unknown setting", m.group(1)
    if m := FUNCTION_RE.search(head):
        return "unknown function", m.group(1)
    if m := TYPE_RE.search(head):
        return "unknown type", m.group(1)
    if m := PARAMETER_RE.search(head):
        return "unknown named parameter", m.group(1)
    if m := STORAGE_RE.search(head):
        return "2.0 storage format not readable", f"database file version {m.group(1)}"
    if m := VERSION_RE.search(head):
        return "2.0 version strings unknown", m.group(1)
    if m := SYNTAX_RE.search(head):
        return "parser rejects 2.0 syntax", f'syntax error at "{m.group(1)}"' if m.group(1) else "syntax error at end"
    if head.startswith("Parser Error"):
        return "parser rejects 2.0 syntax", head[len("Parser Error: "):][:70]
    if head.startswith("Not implemented Error"):
        return "not implemented", head[len("Not implemented Error: "):][:80]
    if "INTERNAL Error" in head:
        return "internal error", head[:90]
    if "Out of Memory Error" in head:
        return "out of memory where C++ is not", head[:90]
    kind = error_kind(head) or "?"
    return f"other error: {kind}", head[:100]


def expected_error_of(root, file, line):
    """The expected error text of the `statement error` record at `line` (1-based)."""
    try:
        lines = open(f"{root}/{file}", encoding="utf-8", errors="replace").read().split("\n")
    except OSError:
        return ""
    index = (line or 1) - 1
    while index < len(lines) and lines[index] != "----" and lines[index] != "":
        index += 1
    if index < len(lines) and lines[index] == "----":
        return "\n".join(lines[index + 1:index + 4])
    return ""


DBGEN_COLUMNS = re.compile(
    r"column (?:[a-z]_)?(s_address|c_address|l_comment|o_comment|c_customer_id|p_name|ps_comment|s_comment|"
    r"c_comment|n_comment|r_comment|p_comment|count\(DISTINCT l_comment\))\(index"
)


def classify_wrong_result(file, message):
    lowered = message.lower()
    if ("explain" in lowered or "physical_plan" in message or "┌" in message
            or "Query Profiling Information" in message):
        return "EXPLAIN / profiler output differs", ""
    if DBGEN_COLUMNS.search(message) or (("tpch" in file or "tpcds" in file) and "Wrong row count" not in message
                                         and re.search(r"Mismatch on row \d+, column [a-z]{1,2}_", message)):
        return "wrong result: TPC-H/TPC-DS generated data differs", ""
    if "aggregate_state" in file or "AGGREGATE_STATE" in message or "export_state" in file:
        return "wrong result: aggregate state export", ""
    if "variant" in file:
        return "wrong result: VARIANT", ""
    if re.search(r"row_group|block_id|segment|storage_info|compression|rowid_gaps|checkpoint", file + message):
        return "wrong result: storage layout / statistics introspection", ""
    return "wrong result: other values", ""


ACCEPT_PATTERNS = [
    ("division by zero", "accepts: integer division by zero is an error in 2.0"),
    ("out of memory", "accepts: expected out-of-memory does not happen (lower memory use)"),
    ("out of buffer", "accepts: expected out-of-memory does not happen (lower memory use)"),
    ("corrupt", "accepts: corrupt or invalid input file not detected"),
    ("gzip", "accepts: corrupt or invalid input file not detected"),
    ("page size", "accepts: corrupt or invalid input file not detected"),
    ("utf8", "accepts: corrupt or invalid input file not detected"),
    ("utf-16", "accepts: corrupt or invalid input file not detected"),
    ("negative offset", "accepts: corrupt or invalid input file not detected"),
    ("int96", "accepts: corrupt or invalid input file not detected"),
    ("geometr", "accepts: corrupt or invalid input file not detected"),
    ("crypto metadata", "accepts: corrupt or invalid input file not detected"),
    ("lambda arrow", "accepts: single-arrow lambda (disabled by default in 2.0)"),
]


def classify_accept(expected):
    lowered = expected.lower()
    for needle, cause in ACCEPT_PATTERNS:
        if needle in lowered:
            return cause
    return "accepts: other statement 2.0 rejects (new check)"


def classify(row, root):
    status = row["status"]
    if status == "timeout":
        return "timeout (600 s)", ""
    if status == "crash":
        reason = row.get("reason") or ""
        if "panicked" in reason:
            m = re.search(r"panicked at ([^:]+):", reason)
            return "crash: Rust panic", m.group(1) if m else ""
        m = re.search(r"worker (.*?) without", reason)
        return "crash: " + (m.group(1) if m else "abnormal exit"), ""
    if status == "skip":
        return "skips where C++ runs the file", row.get("reason") or ""
    failure = row.get("failure") or {}
    message = failure.get("message", "")
    if "Query unexpectedly failed:\n" in message:
        return classify_error(message.split("Query unexpectedly failed:\n", 1)[1])
    if "Query failed with an internal error:\n" in message:
        return "internal error", first_line(message.split("internal error:\n", 1)[1])[:90]
    if "error message did not match expected error message: " in message:
        rest = message.split("error message did not match expected error message: ", 1)[1]
        expected, _, actual = rest.partition("\nActual error: ")
        cause, detail = classify_error(actual)
        if cause in SPECIFIC or cause == "internal error":
            return cause, detail
        plain = re.sub(r"^<!?REGEX>:", "", expected)
        unquoted = plain.replace('"', "").replace(".*", "")
        if '"' in plain and unquoted and unquoted in actual.replace('"', ""):
            return "error text: 2.0 quotes identifiers in messages", first_line(expected)[:80]
        if "Data Corruption Error" in expected:
            return "error text: 2.0 raises Data Corruption Error", first_line(actual)[:60]
        exp_kind, act_kind = error_kind(expected), error_kind(actual)
        if exp_kind and exp_kind != act_kind:
            return "error text: different error type", f"{exp_kind} expected, {act_kind} raised"
        return "error text: other wording or check", first_line(expected)[:80]
    if "Query unexpectedly succeeded!" in message:
        expected = expected_error_of(root, row["file"], failure.get("line"))
        return classify_accept(expected), first_line(expected)[:80]
    if any(marker in message for marker in ("Wrong result in query!", "Wrong row count", "Wrong result hash")):
        return classify_wrong_result(row["file"], message)
    if "Wrong column count" in message:
        return "wrong column count", ""
    if "Failed to load database" in message:
        return classify_error(message.split(": ", 1)[-1])
    if "concurrent loop iteration failed" in message or message.startswith("Failure at "):
        return "concurrent loop iteration fails", ""
    if re.match(r"[A-Za-z ]+ Error: ", message):
        # TestResultHelper::DuckDBConvertResult: casting a result value to VARCHAR failed.
        cause, detail = classify_error(message)
        if cause in SPECIFIC:
            return cause, detail
        return "result value cannot be rendered", first_line(message)[:100]
    return "other runner failure", first_line(message)[:100]


def main():
    rust = load(sys.argv[1])
    cpp = load(sys.argv[2])
    root = sys.argv[3]
    out = sys.argv[4]
    totals = {
        "rust": collections.Counter(r["status"] for r in rust.values()),
        "cpp": collections.Counter(r["status"] for r in cpp.values()),
    }
    passing = set()
    for file, row in rust.items():
        ref = cpp.get(file)
        if row["status"] == "pass" or (
            row["status"] == "skip" and ref and ref["status"] == "skip" and ref.get("reason") == row.get("reason")
        ):
            passing.add(file)
    by_dir = collections.defaultdict(collections.Counter)
    causes = collections.defaultdict(list)
    for file, row in sorted(rust.items()):
        ref = cpp.get(file)
        group = group_of(file)
        by_dir[group]["files"] += 1
        by_dir[group]["rust " + row["status"]] += 1
        if file in passing:
            by_dir[group]["passing"] += 1
            continue
        if not ref or ref["status"] != "pass":
            by_dir[group]["C++ non-pass"] += 1
            continue
        by_dir[group]["gap"] += 1
        cause, detail = classify(row, root)
        failure = row.get("failure") or {}
        causes[cause].append({
            "file": file,
            "detail": detail,
            "line": failure.get("line"),
            "message": (failure.get("message") or row.get("reason") or "")[:1500],
        })
    summary = {
        "totals": {k: dict(v) for k, v in totals.items()},
        "passing": len(passing),
        "by_dir": {k: dict(v) for k, v in sorted(by_dir.items())},
        "causes": {k: v for k, v in sorted(causes.items(), key=lambda kv: -len(kv[1]))},
    }
    json.dump(summary, open(out, "w"), indent=1)
    print("totals", summary["totals"], "passing", len(passing))
    for cause, files in summary["causes"].items():
        details = collections.Counter(f["detail"] for f in files)
        print(f"{len(files):5d}  {cause}")
        for detail, count in details.most_common(6):
            if detail:
                print(f"         {count:4d}  {detail}")


if __name__ == "__main__":
    main()
