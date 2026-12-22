"""Generate the extension entry tables from DuckDB's `extension_entries.hpp`.

EXTENSION_FUNCTION_OVERLOADS is not among them: `generate-function-lists.py` writes it.
"""

import argparse
from pathlib import Path
import re
import subprocess

FUNCTION_TYPES = {
    "SCALAR_FUNCTION_ENTRY": "Scalar",
    "AGGREGATE_FUNCTION_ENTRY": "Aggregate",
    "TABLE_FUNCTION_ENTRY": "Table",
    "PRAGMA_FUNCTION_ENTRY": "Pragma",
    "MACRO_ENTRY": "Macro",
    "TABLE_MACRO_ENTRY": "TableMacro",
}

# What each table maps to its extension.
TABLES = {
    "EXTENSION_SETTINGS": "setting",
    "EXTENSION_SECRET_TYPES": "secret type",
    "EXTENSION_EXTERNAL_RESOURCE_TYPES": "external resource type",
    "EXTENSION_COPY_FUNCTIONS": "copy function",
    "EXTENSION_TYPES": "type",
    "EXTENSION_STORAGE_EXTENSIONS": "database type that is not named like its extension",
    "EXTENSION_COLLATIONS": "collation",
    "EXTENSION_FILE_PREFIXES": "prefix of the paths a file system serves",
    "EXTENSION_FILE_POSTFIXES": "end of a file name",
    "EXTENSION_FILE_CONTAINS": "part of a file name",
    "EXTENSION_SECRET_PROVIDERS": "secret `type/provider` (one extension is misspelled in DuckDB too)",
    "EXTENSION_LOG_TYPES": "log type",
}


def body(header, name):
    start = re.search(rf"\b{name}\[\] = \{{", header)
    if not start:
        raise ValueError(f"{name} is not in the header")
    return header[start.end():header.index("};", start.end())]


def generate(header):
    out = [
        "//! The tables of DuckDB's `duckdb/main/extension_entries.hpp`, written by",
        "//! `scripts/generate-extension-entries.py`.",
        "",
        "use super::ExtensionFunctionType;",
        "",
    ]
    text = body(header, "EXTENSION_FUNCTIONS")
    rows = re.findall(r'\{"([^"]+)",\s*"([^"]+)",\s*CatalogType::(\w+)\}', text)
    if not rows or len(rows) != text.count("CatalogType::"):
        raise ValueError("EXTENSION_FUNCTIONS has rows of another form")
    out += [
        "/// (function, extension, type).",
        "pub const EXTENSION_FUNCTIONS: &[(&str, &str, ExtensionFunctionType)] = &[",
        *(f'("{name}", "{extension}", ExtensionFunctionType::{FUNCTION_TYPES[ty]}),'
          for name, extension, ty in rows),
        "];",
    ]
    for table, key in TABLES.items():
        text = body(header, table)
        rows = re.findall(r'\{"([^"]+)",\s*"([^"]+)"\}', text + "}")
        if not rows or 4 * len(rows) != text.count('"'):
            raise ValueError(f"{table} has rows of another form")
        out += [
            "",
            f"/// ({key}, extension).",
            f"pub const {table}: &[(&str, &str)] = &[",
            *(f'("{name}", "{extension}"),' for name, extension in rows),
            "];",
        ]
    names = re.findall(r'"([^"]+)"', body(header, "AUTOLOADABLE_EXTENSIONS"))
    out += [
        "",
        "/// The extensions DuckDB loads by itself with `autoload_known_extensions`.",
        "pub const AUTOLOADABLE_EXTENSIONS: &[&str] = &[",
        *(f'"{name}",' for name in names),
        "];",
        "",
    ]
    return "\n".join(out)


def main():
    workspace = Path(__file__).resolve().parents[1]
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path,
                        default=workspace / ".context/artifacts/duckdb-src/duckdb-2.0.1")
    parser.add_argument("--output", type=Path,
                        default=workspace / "crates/function/src/extension_entries/tables.rs")
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    header = (args.source / "src/include/duckdb/main/extension_entries.hpp").read_text()
    text = subprocess.run(
        ["rustfmt", "--edition", "2024", "--config-path", str(workspace)],
        input=generate(header), capture_output=True, text=True, check=True).stdout
    if args.check:
        if args.output.read_text() != text:
            raise SystemExit(f"{args.output} is out of date")
        return
    args.output.parent.mkdir(exist_ok=True)
    args.output.write_text(text)


if __name__ == "__main__":
    main()
