"""compare_exact.py cpp.jsonl rust.jsonl statements.jsonl [report]

Byte-for-byte comparison of `json_serialize_sql` output: DuckDB 2.0.1 (cpp.jsonl, from
cpp_serialize.py) against roastedDuck (rust.jsonl, from the parser's `json_dump` example),
without normalization. Statements where both sides fail are compared on their errors too.

Prints the count of identical outputs and groups the differences by the first differing JSON
path (with array indexes and the values of `class` / `type` folded into the path), so that the
remaining work is visible by category. With a report path, writes one example per category.
"""
import json
import re
import sys
from collections import Counter, defaultdict


def load(path):
    rows = {}
    for line in open(path):
        if line.strip():
            row = json.loads(line)
            rows[row["id"]] = row["json"]
    return rows


def label(node):
    if isinstance(node, dict):
        for key in ("class", "type"):
            value = node.get(key)
            if isinstance(value, str):
                return value
    return None


def first_difference(a, b, path="$"):
    """The first path where a and b differ, and a short description."""
    if type(a) is not type(b):
        return path, f"type {type(a).__name__} != {type(b).__name__}"
    if isinstance(a, dict):
        if list(a) != list(b):
            missing = [k for k in a if k not in b]
            extra = [k for k in b if k not in a]
            if missing or extra:
                return path, f"keys -{missing} +{extra}"
            return path, "key order"
        for key in a:
            sub = label(a[key])
            result = first_difference(a[key], b[key], f"{path}.{key}" + (f"<{sub}>" if sub else ""))
            if result:
                return result
        return None
    if isinstance(a, list):
        if len(a) != len(b):
            return path, f"len {len(a)} != {len(b)}"
        for i, (x, y) in enumerate(zip(a, b)):
            sub = label(x)
            result = first_difference(x, y, f"{path}[]" + (f"<{sub}>" if sub else ""))
            if result:
                return result
        return None
    if a != b:
        return path, f"{json.dumps(a)[:60]} != {json.dumps(b)[:60]}"
    return None


def category(path, what):
    # keep the last few path components; strip value details
    parts = re.split(r"(?=\.)", path)
    tail = "".join(parts[-3:])
    kind = what.split(" ")[0] if not what.startswith('"') and not what[0:1].isdigit() else "value"
    if what.startswith("keys"):
        kind = what
    return f"{tail} :: {kind}"


def main():
    cpp = load(sys.argv[1])
    rust = load(sys.argv[2])
    statements = {}
    for line in open(sys.argv[3]):
        if line.strip():
            row = json.loads(line)
            statements[row["id"]] = row["sql"]
    report = sys.argv[4] if len(sys.argv) > 4 else None
    identical = 0
    missing = 0
    categories = Counter()
    examples = defaultdict(list)
    for sid, cjson in cpp.items():
        if sid not in rust:
            missing += 1
            continue
        rjson = rust[sid]
        if cjson == rjson:
            identical += 1
            continue
        try:
            a, b = json.loads(cjson), json.loads(rjson)
        except json.JSONDecodeError:
            categories["invalid json"] += 1
            continue
        diff = first_difference(a, b)
        if diff is None:
            cat = "formatting only"
        else:
            cat = category(*diff)
        categories[cat] += 1
        if len(examples[cat]) < 3:
            examples[cat].append((sid, diff))
    total = len(cpp)
    print(f"statements: {total}, identical: {identical} ({100.0 * identical / max(total, 1):.2f}%), "
          f"different: {total - identical - missing}, missing on rust: {missing}")
    for cat, count in categories.most_common(60):
        print(f"{count:7d}  {cat}")
    if report:
        with open(report, "w") as out:
            for cat, count in categories.most_common():
                out.write(f"== {count} {cat}\n")
                for sid, diff in examples[cat]:
                    out.write(f"  [{sid}] {statements.get(sid, '')[:300]!r}\n      {diff}\n")


main()
