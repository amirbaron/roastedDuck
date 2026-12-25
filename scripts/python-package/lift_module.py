"""Moves the native module of a wheel to the top level, where duckdb's own wheel has it.

maturin can put an extension module into a package or build it without other packages, but not
place a top-level one beside them, so it builds `duckdb/_duckdb` and this moves it.
"""

import base64
import csv
import hashlib
import io
import re
import sys
import zipfile
from pathlib import Path

BUILT = re.compile(r"duckdb/(_duckdb\.[^/]+\.(?:so|pyd))")


def lift(wheel: Path) -> None:
    partial = wheel.with_suffix(".partial")
    records = []
    with zipfile.ZipFile(wheel) as built, zipfile.ZipFile(partial, "w", zipfile.ZIP_DEFLATED) as lifted:
        modules = [item for item in built.infolist() if BUILT.fullmatch(item.filename)]
        if len(modules) != 1:
            message = f"{wheel.name} has {len(modules)} native modules in duckdb/ where it needs one"
            raise RuntimeError(message)
        for item in built.infolist():
            if item.filename.endswith(".dist-info/RECORD"):
                record = item
                continue
            data = built.read(item)
            item.filename = BUILT.sub(r"\1", item.filename)
            lifted.writestr(item, data)
            digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=").decode()
            records.append([item.filename, f"sha256={digest}", len(data)])
        text = io.StringIO(newline="")
        csv.writer(text, lineterminator="\n").writerows([*records, [record.filename, "", ""]])
        lifted.writestr(record, text.getvalue())
    partial.replace(wheel)


if __name__ == "__main__":
    for argument in sys.argv[1:]:
        lift(Path(argument))
