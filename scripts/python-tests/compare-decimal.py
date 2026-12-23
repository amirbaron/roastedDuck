"""Isolated real Decimal binding, Pandas and storage/cast outcomes, without normalization."""

import json
from decimal import Decimal
from pathlib import Path
import struct
import sys

import duckdb
import pandas as pd


VALUES = ["0", "-0", "0.00", "-0.00", "1", "-12.34", "0.001", "-0.00001",
          "1.2300", "1E1", "-1E1", "1E5", "123E5", "0E5", "1E18", "1E19",
          "1E20", "1E21", "-1E21", "1E37", "1E38", "1E39", "1E255", "1E256",
          "1E257", "1E-18", "1E-37", "1E-38", "1E-39", "1E-255", "1E-256",
          "1E-257", "99999999999999999999999999999999999999",
          "999999999999999999999999999999999999999", "NaN", "-NaN", "sNaN", "-sNaN",
          "Infinity", "-Infinity", "1E2147483647", "1E2147483648", "1E-2147483648",
          "1E-2147483649"]


def encoded(x):
    if isinstance(x, Decimal):
        t = x.as_tuple()
        return {"decimal": str(x), "sign": t.sign, "digits": list(t.digits), "exponent": t.exponent}
    if isinstance(x, float):
        return {"float_hex": x.hex(), "float_bits": struct.pack("!d", x).hex()}
    if isinstance(x, (list, tuple)):
        return [encoded(y) for y in x]
    if isinstance(x, dict):
        return {key: encoded(value) for key, value in x.items()}
    return x


def routes_of(index, value):
    outcomes = {}
    routes = ["parameter", "boxed", "insert-double", "cast-decimal"]
    # The values after these are limits of the binder, not of the inference of a column's type.
    if index < 40:
        routes += ["pandas-single", "pandas-mixed", "pandas-nested-list", "pandas-nested-struct"]
    for route in routes:
        con = duckdb.connect()
        try:
            if route == "parameter":
                result = con.execute("SELECT typeof(?), ?::VARCHAR, ?", [value] * 3)
            elif route == "boxed":
                boxed = duckdb.Value(value, duckdb.sqltypes.DOUBLE)
                result = con.execute("SELECT typeof(?), ?::VARCHAR, ?", [boxed] * 3)
            elif route == "insert-double":
                con.execute("CREATE TABLE inserted(v DOUBLE)")
                con.execute("INSERT INTO inserted VALUES (?)", [value])
                result = con.execute("SELECT typeof(v), v::VARCHAR, v FROM inserted")
            elif route == "cast-decimal":
                result = con.execute("SELECT CAST(? AS DECIMAL(38,10))", [value])
            else:
                if route == "pandas-nested-list":
                    values = [[value, Decimal("1.23"), None]]
                elif route == "pandas-nested-struct":
                    values = [{"target": value, "base": Decimal("1.23")}]
                else:
                    values = [value] if route == "pandas-single" else [value, Decimal("1.23"), None]
                frame = pd.DataFrame({"v": pd.Series(values, dtype=object)})
                con.register("decimal_frame", frame)
                result = con.execute("SELECT typeof(v), v::VARCHAR, v FROM decimal_frame")
            outcomes[route] = {"description": [str(x[1]) for x in result.description],
                               "rows": encoded(result.fetchall())}
        except Exception as error:
            outcomes[route] = {"error": type(error).__name__, "message": str(error)}
        finally:
            con.close()
    return outcomes


report = {}
for index, text in enumerate(VALUES):
    for route, outcome in routes_of(index, Decimal(text)).items():
        report[f"{text}/{route}"] = outcome
Path(sys.argv[1]).write_text(json.dumps({"outcomes": report}, indent=2) + "\n")
