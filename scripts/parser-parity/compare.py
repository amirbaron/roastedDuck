"""parity.py cpp.jsonl rust.jsonl statements.jsonl [report]

Compares DuckDB 2.0.1's json_serialize_sql (cpp.jsonl) with roastedDuck's (rust.jsonl, the 1.5.6 JSON
format of roastedDuck's parse tree) after normalizing both to a common shape:

- 2.0 additions are dropped: query_location_length, qualified_name, is_legacy_function_call,
  limit_type, ... (roastedDuck keeps DuckDB 1.5.6's parse-tree classes; see docs/v2.0-parser-port.md).
- constants become (category, value): 2.0 `literal {kind, text}` and 1.5.6 `value {type, value}`.
- function `arguments [{name, expression}]` (2.0) become `children` (1.5.6).
- cast target types (2.0 `type_expr`, 1.5.6 `cast_type`) become a type string.
- query locations are compared separately (reported, not part of the verdict).
"""
import json
import sys
from collections import Counter
from decimal import Decimal, InvalidOperation

KEEP_LOCATIONS = [False]
DROP = {"query_location_length", "qualified_name", "is_legacy_function_call", "limit_type", "is_implicit",
        "has_ignore_nulls", "payload_aggregates", "syntax_type", "repeatable", "nearest_approx", "nearest_k",
        "nearest_metric", "nearest_expression", "nearest_type"}
INT_TYPES = {"TINYINT", "SMALLINT", "INTEGER", "BIGINT", "HUGEINT", "UTINYINT", "USMALLINT", "UINTEGER",
             "UBIGINT", "UHUGEINT", "BIGNUM"}
NUM_TYPES = {"DECIMAL", "DOUBLE", "FLOAT"}


def number(text):
    try:
        value = Decimal(str(text).replace("_", ""))
        if value == 0:
            return "0"
        return format(value.normalize(), "f")
    except (InvalidOperation, ValueError):
        return str(text)


def literal_canon(lit):
    kind = lit.get("kind")
    text = lit.get("text", "")
    if kind == "NULL_LITERAL":
        return ["NULL", None]
    if kind == "INTEGER":
        return ["NUM", number(text)]
    if kind in ("NUMERIC", "DECIMAL", "DOUBLE", "FLOAT"):
        return ["NUM", number(text)]
    if kind == "STRING":
        return ["STR", text]
    if kind == "BOOLEAN":
        return ["BOOL", str(text).lower() in ("true", "t", "1")]
    return [kind, text]


def value_canon(val):
    if not isinstance(val, dict):
        return ["?", val]
    ty = val.get("type") or {}
    tid = ty.get("id") if isinstance(ty, dict) else ty
    if val.get("is_null"):
        return ["NULL", None]
    v = val.get("value")
    if tid in INT_TYPES:
        if isinstance(v, dict):  # hugeint {upper, lower}
            try:
                v = (int(v["upper"]) << 64) + int(v["lower"])
            except (KeyError, ValueError, TypeError):
                pass
        return ["NUM", number(v)]
    if tid in NUM_TYPES:
        info = ty.get("type_info") or {}
        scale = info.get("scale") if isinstance(info, dict) else None
        if tid == "DECIMAL" and scale is not None and not isinstance(v, str):
            if isinstance(v, dict):
                try:
                    v = (int(v["upper"]) << 64) + int(v["lower"])
                except (KeyError, ValueError, TypeError):
                    pass
            try:
                return ["NUM", number(Decimal(int(v)).scaleb(-int(scale)))]
            except (InvalidOperation, ValueError, TypeError):
                return ["NUM", str(v)]
        return ["NUM", number(v)]
    if tid == "VARCHAR":
        return ["STR", v]
    if tid == "BOOLEAN":
        return ["BOOL", bool(v)]
    return [tid, v]


TYPE_ALIASES = {
    "INT": "INTEGER", "INT4": "INTEGER", "SIGNED": "INTEGER", "INTEGER": "INTEGER",
    "INT8": "BIGINT", "LONG": "BIGINT", "BIGINT": "BIGINT", "OID": "BIGINT",
    "INT2": "SMALLINT", "SHORT": "SMALLINT", "SMALLINT": "SMALLINT", "INT16": "SMALLINT", "INT32": "INTEGER",
    "INT64": "BIGINT",
    "INT1": "TINYINT", "TINYINT": "TINYINT",
    "UINT8": "UTINYINT", "UTINYINT": "UTINYINT", "UINT16": "USMALLINT", "USMALLINT": "USMALLINT",
    "UINT32": "UINTEGER", "UINTEGER": "UINTEGER", "UINT64": "UBIGINT", "UBIGINT": "UBIGINT",
    "UINT128": "UHUGEINT", "UHUGEINT": "UHUGEINT", "INT128": "HUGEINT", "HUGEINT": "HUGEINT",
    "FLOAT4": "FLOAT", "REAL": "FLOAT", "FLOAT": "FLOAT", "FLOAT8": "DOUBLE", "DOUBLE": "DOUBLE",
    "STRING": "VARCHAR", "TEXT": "VARCHAR", "VARCHAR": "VARCHAR", "CHAR": "VARCHAR", "BPCHAR": "VARCHAR",
    "NVARCHAR": "VARCHAR",
    "BOOL": "BOOLEAN", "BOOLEAN": "BOOLEAN", "LOGICAL": "BOOLEAN",
    "NUMERIC": "DECIMAL", "DECIMAL": "DECIMAL",
    "BYTEA": "BLOB", "BLOB": "BLOB", "BINARY": "BLOB", "VARBINARY": "BLOB",
    "DATETIME": "TIMESTAMP", "TIMESTAMP": "TIMESTAMP", "TIMESTAMP_US": "TIMESTAMP",
    "TIMESTAMPTZ": "TIMESTAMP WITH TIME ZONE", "TIMESTAMP WITH TIME ZONE": "TIMESTAMP WITH TIME ZONE",
    "TIMETZ": "TIME WITH TIME ZONE", "TIME WITH TIME ZONE": "TIME WITH TIME ZONE",
    "BITSTRING": "BIT", "BIT": "BIT", "VARINT": "BIGNUM", "BIGNUM": "BIGNUM",
    "STRUCT": "STRUCT", "ROW": "STRUCT", "LIST": "LIST",
}


def type_name_canon(node):
    """A TYPE expression (2.0 type_expr, or the expr of 1.5.6's unbound type info) as a string."""
    if not isinstance(node, dict):
        return str(node)
    name = node.get("type_name", "")
    children = node.get("children") or []
    parts = []
    for child in children:
        if isinstance(child, dict) and child.get("class") == "TYPE":
            parts.append(type_name_canon(child))
        elif isinstance(child, dict) and child.get("class") == "CONSTANT":
            value = canon(child).get("value")
            parts.append(str(value[1]) if isinstance(value, list) else str(value))
        else:
            parts.append(json.dumps(canon(child), sort_keys=True))
    prefix = ".".join(p for p in (node.get("catalog", ""), node.get("schema", "")) if p)
    upper = name.upper()
    full = (prefix + "." if prefix else "") + TYPE_ALIASES.get(upper, upper)
    return full + ("(" + ",".join(parts) + ")" if parts else "")


def logical_type_canon(ty):
    if not isinstance(ty, dict):
        return str(ty)
    tid = ty.get("id")
    info = ty.get("type_info")
    if isinstance(info, dict):
        if info.get("type") == "UNBOUND_TYPE_INFO" and "name" in info:
            name = str(info.get("name", "")).upper()
            name = TYPE_ALIASES.get(name, name)
            prefix = ".".join(p for p in (info.get("catalog", ""), info.get("schema", "")) if p)
            mods = []
            for modifier in info.get("user_type_modifiers") or []:
                value = modifier.get("value") if isinstance(modifier, dict) else modifier
                mods.append(str(value))
            return (prefix + "." if prefix else "") + name + ("(" + ",".join(mods) + ")" if mods else "")
        if tid == "DECIMAL" and "width" in info:
            return f"DECIMAL({info.get('width')},{info.get('scale')})"
        if tid == "LIST" and "child_type" in info:
            return f"LIST({logical_type_canon(info['child_type'])})"
        if tid == "ARRAY" and "child_type" in info:
            return f"ARRAY({logical_type_canon(info['child_type'])},{info.get('size')})"
        if tid == "MAP" and "child_type" in info:
            entry = info["child_type"].get("type_info") or {}
            kids = entry.get("child_types") or []
            return "MAP(" + ",".join(logical_type_canon(k.get("second")) for k in kids) + ")"
        if tid in ("STRUCT", "UNION") and "child_types" in info:
            kids = info["child_types"]
            if tid == "UNION" and kids and kids[0].get("first") == "":
                kids = kids[1:]  # the union's tag
            return tid + "(" + ",".join(logical_type_canon(k.get("second")) for k in kids) + ")"
    if tid == "UNBOUND" and isinstance(info, dict):
        expr = info.get("expr")
        if expr is not None:
            return type_name_canon(expr)
    return TYPE_ALIASES.get(str(tid), str(tid))


def setop_children(node):
    """The operands of a set operation, flattening nested operations of the same kind."""
    result = []
    for key in ("left", "right"):
        child = node.get(key)
        if child is None:
            continue
        if (isinstance(child, dict) and child.get("type") == "SET_OPERATION_NODE"
                and child.get("setop_type") == node.get("setop_type") and child.get("setop_all") == node.get("setop_all")
                and not child.get("modifiers") and not (child.get("cte_map") or {}).get("map")):
            result.extend(setop_children(child) if "left" in child and child.get("left") is not None
                          else child.get("children", []))
        else:
            result.append(child)
    return result


def flatten_setop(node):
    """Operands of a set operation as a flat list (nested operations of the same kind without
    modifiers or CTEs are merged), from either format (left/right or children)."""
    if node.get("left") is not None or node.get("right") is not None:
        operands = [node.get("left"), node.get("right")]
    else:
        operands = list(node.get("children") or [])
    result = []
    for child in operands:
        if child is None:
            continue
        if (isinstance(child, dict) and child.get("type") == "SET_OPERATION_NODE"
                and child.get("setop_type") == node.get("setop_type") and child.get("setop_all") == node.get("setop_all")
                and not child.get("modifiers") and not (child.get("cte_map") or {}).get("map")):
            result.extend(flatten_setop(child))
        else:
            result.append(child)
    return result


def canon(node):
    if isinstance(node, list):
        return [canon(x) for x in node]
    if not isinstance(node, dict):
        return node
    node = dict(node)
    if node.get("type") == "SET_OPERATION_NODE":
        node["children"] = flatten_setop(node)
        node.pop("left", None)
        node.pop("right", None)
    if "query" in node and isinstance(node.get("query"), dict) and "node" in node["query"] and "aliases" in node:
        # 1.5.6 CTE info: query (a SelectStatement); 2.0: query_node
        node["query_node"] = node.pop("query")["node"]
    if node.get("type") == "LIMIT_MODIFIER" and node.get("limit_type") == "PERCENTAGE":
        node["type"] = "LIMIT_PERCENT_MODIFIER"
    if node.get("class") == "WINDOW":
        # 1.5.6 keeps lead/lag's offset and default apart; 2.0 keeps them as arguments
        extra = [node.get(key) for key in ("offset_expr", "default_expr") if node.get(key) is not None]
        node.pop("offset_expr", None)
        node.pop("default_expr", None)
        if extra:
            node["children"] = list(node.get("children") or []) + extra
    out = {}
    for key, value in node.items():
        if key in DROP or (key == "query_location" and not KEEP_LOCATIONS[0]) or key.startswith("nearest") or key in ("sample_rate", "ranking_expression", "materialized"):
            continue
        if key == "literal" and isinstance(value, dict) and "kind" in value:
            out["value"] = literal_canon(value)
        elif key == "value" and node.get("class") == "CONSTANT":
            out["value"] = value_canon(value)
        elif key == "arguments" and node.get("class") in ("FUNCTION", "WINDOW"):
            children = []
            for argument in value:
                expression = dict(argument.get("expression") or {})
                # 1.5.6 names an argument by the alias of its expression
                if argument.get("name") and not expression.get("alias"):
                    expression["alias"] = argument["name"]
                children.append(canon(expression))
            out["children"] = children
        elif key == "type_expr" and node.get("class") == "CAST":
            out["cast_type"] = type_name_canon(value)
        elif key == "cast_type" and node.get("class") == "CAST":
            out["cast_type"] = logical_type_canon(value)
        else:
            out[key] = canon(value)
    return out


def first_diff(a, b, path=""):
    if type(a) is not type(b):
        return path or "<root>"
    if isinstance(a, dict):
        for key in sorted(set(a) | set(b)):
            if key not in a or key not in b:
                return f"{path}.{key}(missing)"
            d = first_diff(a[key], b[key], f"{path}.{key}")
            if d:
                return d
        return None
    if isinstance(a, list):
        if len(a) != len(b):
            return f"{path}[len]"
        for i, (x, y) in enumerate(zip(a, b)):
            d = first_diff(x, y, f"{path}[{i}]")
            if d:
                return d
        return None
    return None if a == b else path


def at_path(node, path):
    """The subtree a first_diff path leads to (first element of lists), as JSON."""
    import re as _re
    parts = [p for p in _re.sub(r"\[(\d+)\]", r".[\1]", path.replace("[len]", "")).split(".") if p]
    for part in parts:
        part = part.replace("(missing)", "")
        m = _re.fullmatch(r"\[(\d+)\]", part)
        if m:
            if isinstance(node, list) and int(m.group(1)) < len(node):
                node = node[int(m.group(1))]
            continue
        if isinstance(node, dict) and part in node:
            node = node[part]
        else:
            break
    return json.dumps(node, sort_keys=True)


def locations(node, out):
    if isinstance(node, list):
        for x in node:
            locations(x, out)
    elif isinstance(node, dict):
        if "class" in node and "query_location" in node and node.get("class") != "TYPE":
            out.append((node["class"], node["query_location"]))
        for v in node.values():
            locations(v, out)
    return out


def main():
    cpp = {}
    for line in open(sys.argv[1]):
        r = json.loads(line)
        cpp[r["id"]] = r["json"]
    rust = {}
    for line in open(sys.argv[2]):
        r = json.loads(line)
        rust[r["id"]] = r["json"]
    sql = {}
    for line in open(sys.argv[3]):
        r = json.loads(line)
        sql[r["id"]] = r["sql"]
    report = open(sys.argv[4], "w") if len(sys.argv) > 4 else None
    total = same = same_loc = 0
    cats = Counter()
    examples = {}
    for id_, cjson in cpp.items():
        if not cjson.startswith('{"error":false'):
            continue
        total += 1
        rjson = rust.get(id_)
        if rjson is None or not rjson.startswith('{"error":false'):
            cat = "rust error: " + (json.loads(rjson).get("error_message", "")[:60] if rjson else "missing")
            cats[cat] += 1
            examples.setdefault(cat, id_)
            continue
        c = json.loads(cjson)
        r = json.loads(rjson)
        cc, rc = canon(c), canon(r)
        if cc == rc:
            same += 1
            KEEP_LOCATIONS[0] = True
            if canon(c) == canon(r):
                same_loc += 1
            KEEP_LOCATIONS[0] = False
            continue
        d = first_diff(cc, rc) or "?"
        # keep the last two path components (without list indices) as the category
        import re as _re
        cat = "diff: " + ".".join(_re.sub(r"\[\d+\]", "[]", d).split(".")[-2:])
        cats[cat] += 1
        examples.setdefault(cat, id_)
        if report:
            report.write(f"=== {id_} {cat}\n{sql.get(id_)}\n--- cpp\n{at_path(cc, d)[:1500]}\n"
                         f"--- rust\n{at_path(rc, d)[:1500]}\n")
    print(f"serializable SELECTs (2.0.1): {total}")
    print(f"identical after normalization: {same} ({100.0 * same / max(total, 1):.1f}%)")
    print(f"  of which with identical query locations: {same_loc}")
    for cat, n in cats.most_common(40):
        print(f"{n:6d}  {cat}   e.g. id {examples[cat]}: {sql.get(examples[cat], '')[:90]!r}")


main()
