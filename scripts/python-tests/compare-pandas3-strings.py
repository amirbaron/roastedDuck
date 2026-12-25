"""Observe Pandas 3 strings through public clients; compare both engines' records.

Each scan checks its values, a mutation of the frame and a relation that outlives it.
"""
import gc
import json
from pathlib import Path
import sys

import duckdb
import pandas as pd

assert int(pd.__version__.split(".")[0]) >= 3
try:
    import pyarrow as pa
except ModuleNotFoundError:
    pa = None

descriptors = [
    ("default", None),
    ("str", "str"),
    ("python-nan", pd.StringDtype(storage="python", na_value=float("nan"))),
    ("python-NA", pd.StringDtype(storage="python", na_value=pd.NA)),
]
if pa is not None:
    descriptors.extend([
        ("pyarrow-nan", pd.StringDtype(storage="pyarrow", na_value=float("nan"))),
        ("pyarrow-NA", pd.StringDtype(storage="pyarrow", na_value=pd.NA)),
    ])

vectors = [
    ("unicode-nul-null", ["duck", "雪", None, "a\x00b", "", "🌍"]),
    ("empty", []),
    ("all-null", [None, None]),
    ("vector-boundaries", (["duck", "雪", None, "a\x00b"] * 1537)[13:4110]),
]
outcomes = {}
for descriptor, dtype in descriptors:
    for case, values in vectors:
        # Empty/all-NULL values cannot infer a string type. Their explicit
        # StringDtype cases below test that contract without assuming inference.
        if dtype is None and case in {"empty", "all-null"}:
            continue
        frame = pd.DataFrame({"x": pd.Series(values, dtype=dtype)})
        record = {
            "dtype": str(frame.x.dtype),
            "storage": getattr(frame.x.dtype, "storage", None),
        }
        with duckdb.connect(config={"threads": 1}) as connection:
            try:
                relation = connection.from_df(frame)
                expected_rows = [(value,) for value in values]
                assert relation.columns == ["x"]
                assert [str(value) for value in relation.types] == ["VARCHAR"]
                rows = relation.fetchall()
                assert rows == expected_rows, (rows[:8], expected_rows[:8])
                record["rows"] = rows
                if values:
                    frame.loc[0, "x"] = "NEW"
                    assert frame.loc[0, "x"] == "NEW"
                    # Pandas 3 copy-on-write preserves the relation's bound
                    # frame, as observed on the frozen C++ client.
                    rows = relation.fetchall()
                    assert rows == expected_rows, (rows[:8], expected_rows[:8])
                    record["mutated_rows"] = rows
                del frame
                gc.collect()
                retained = relation.fetchall()
                assert retained == expected_rows
                record["retained_rows"] = retained
                connection.close()
                try:
                    relation.fetchall()
                except Exception as error:
                    record["closed_connection_error"] = {
                        "type": type(error).__name__, "message": str(error)
                    }
                else:
                    raise AssertionError("closed connection remained usable")
            except Exception as error:
                record["error"] = {"type": type(error).__name__, "message": str(error)}
        outcomes[f"{descriptor}/{case}"] = record

Path(sys.argv[1]).write_text(json.dumps({"outcomes": outcomes}, indent=2, ensure_ascii=False) + "\n")
