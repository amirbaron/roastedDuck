#!/usr/bin/env python3
"""Writes every ordered pair of a list of types, as `source\\ttarget` lines, for the CastCanThrow oracle."""
import sys

TYPES = [
    "BOOLEAN", "TINYINT", "SMALLINT", "INTEGER", "BIGINT", "HUGEINT", "UTINYINT", "USMALLINT", "UINTEGER",
    "UBIGINT", "UHUGEINT", "FLOAT", "DOUBLE", "DECIMAL(2,0)", "DECIMAL(4,1)", "DECIMAL(9,2)", "DECIMAL(18,3)",
    "DECIMAL(38,10)", "DECIMAL(38,0)", "DATE", "TIME", "TIME_NS", "TIMETZ", "TIMESTAMP", "TIMESTAMP_S",
    "TIMESTAMP_MS", "TIMESTAMP_NS", "TIMESTAMPTZ", "INTERVAL", "VARCHAR", "BLOB", "BIT", "UUID", "JSON", "BIGNUM",
    "INTEGER[]", "BIGINT[]", "VARCHAR[]", "INTEGER[2]", "BIGINT[2]", "INTEGER[3]", "STRUCT(a INTEGER)",
    "STRUCT(a BIGINT)", "STRUCT(a VARCHAR)", "STRUCT(a INTEGER, b VARCHAR)", "STRUCT(b VARCHAR, a INTEGER)",
    "MAP(INTEGER, INTEGER)", "MAP(BIGINT, INTEGER)", "MAP(VARCHAR, INTEGER)", "MAP(INTEGER, VARCHAR)",
    "UNION(a INTEGER)", "UNION(a INTEGER, b VARCHAR)",
]
with open(sys.argv[1], "w") as out:
    for source in TYPES:
        for target in TYPES:
            out.write(f"{source}\t{target}\n")
