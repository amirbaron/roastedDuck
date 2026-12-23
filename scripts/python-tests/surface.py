"""Compares every name of the native modules of two installed clients.

Usage: surface.py CPP_PYTHON RUST_PYTHON

A name's type, docstring, module, qualified name, repr and bases are compared, for the members of
classes too. The kinds of function and class objects that nanobind and CPython make are not.
"""

import json
import re
import subprocess
import sys

NANOBIND = ("nanobind.nb_method", "nanobind.nb_func", "nanobind.nb_type", "nanobind.nb_type_0")


def described(member):
    def read(attribute):
        try:
            return repr(getattr(member, attribute))
        except Exception as error:
            return type(error).__name__

    entry = {name: read(name) for name in ("__doc__", "__module__", "__name__", "__qualname__")}
    kind = type(member)
    entry["type"] = f"{kind.__module__}.{kind.__name__}"
    entry["repr"] = re.sub(r"0x[0-9a-f]+", "<address>", repr(member))[:200]
    if isinstance(member, type):
        entry["bases"] = [base.__name__ for base in member.__mro__]
    return entry


def dump():
    import duckdb  # noqa: F401, the package loads every module

    surface = {}
    for module_name in sorted(name for name in sys.modules if name.split(".")[0] == "_duckdb"):
        for name, member in sorted(vars(sys.modules[module_name]).items()):
            surface[f"{module_name}.{name}"] = described(member)
            if isinstance(member, type) and not issubclass(member, BaseException):
                for inner, value in sorted(vars(member).items()):
                    surface[f"{module_name}.{name}.{inner}"] = described(value)
    print(json.dumps(surface))


def main():
    expected, actual = (
        json.loads(subprocess.run([python, "-P", __file__], capture_output=True, text=True, check=True).stdout)
        for python in sys.argv[1:3]
    )
    differences = 0
    for name in sorted(expected.keys() | actual.keys()):
        if name not in expected or name not in actual:
            differences += 1
            print(f"{name}: only in {'cpp' if name in expected else 'rust'}")
            continue
        cpp, rust = expected[name], actual[name]
        for key in cpp.keys() | rust.keys():
            bound = cpp["type"] in NANOBIND and (
                key in ("type", "repr") or (key == "__module__" and rust[key] == "AttributeError")
            )
            if cpp.get(key) != rust.get(key) and not bound:
                differences += 1
                print(f"{name} {key}\n  cpp  {cpp.get(key)}\n  rust {rust.get(key)}")
    print(f"{len(expected)} and {len(actual)} names, {differences} differences")


if len(sys.argv) == 1:
    dump()
else:
    main()
