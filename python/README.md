# roastedDuck Python package

- `duckdb`, `adbc_driver_duckdb` and `_duckdb-stubs` are the files of duckdb-python 2.0.1, pinned in
  [upstream.json](upstream.json) and under its [licence](LICENSE-UPSTREAM). One line differs: the name of
  the distribution in `duckdb/_version.py`.
- `crates/python` is the native module `_duckdb` below them, on the Rust engine.
- `PYPI_README.md` is the description of the wheel.

[docs/python-bindings.md](../docs/python-bindings.md) has the design, what was checked and how to repeat it.

Build a wheel from the repository root, where `pyproject.toml` is, with the pinned Rust toolchain:

```sh
python -m pip wheel --no-deps --wheel-dir /path/to/output .
```

`maturin build` works too, but leaves the native module inside `duckdb/`. Move it with
`python scripts/python-package/lift_module.py WHEEL`, as the build backend and the release scripts do.
