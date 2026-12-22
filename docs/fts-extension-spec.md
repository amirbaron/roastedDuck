# FTS: roastedDuck's compatible implementation

Features are available in normal builds, without a feature gate. No C/C++ code is linked and no
C++ extension binary is loaded.

## Pinned contract

DuckDB **2.0.1** pins
[`duckdb-fts@623ee80e`](https://github.com/duckdb/duckdb-fts/tree/623ee80e0bd5a771347f7dd320915cc3ef2fb965)
and patches it (`.github/patches/extensions/fts/`). The contract is that source: `src/*.cpp`, the SQL
in `src/sql/`, and the behaviour the README documents. Snowball 3.0.0 comes with it, in
`third_party/snowball`; the algorithms and their names follow its `libstemmer/modules.h`.

An index is ordinary SQL: a schema with tables, views and macros, and triggers on the indexed table.
The extension only generates that SQL, so an index is compatible when the generated text is the same.
roastedDuck therefore keeps DuckDB's SQL files unchanged in `crates/roastedduck/src/fts/sql/` and
fills in the same values.

## SQL surface

- `stem(VARCHAR, VARCHAR) -> VARCHAR`: 36 algorithms with 115 names, and `none`.
- `fts_tokenize_opensearch_standard(VARCHAR) -> VARCHAR[]`: words by the rules of Unicode 17.
- `fts_analyze_pattern(VARCHAR, VARCHAR) -> STRUCT(...)`: checks a wildcard or regex pattern, and
  finds the literal the index can look up.
- `fts_near_tf(BIGINT[], BIGINT[], BIGINT, BIGINT) -> BIGINT`: how often terms occur near each other.
- `PRAGMA create_fts_index(table, id, column, ...)` with `stemmer`, `tokenizer`, `stopwords`,
  `ignore`, `strip_accents`, `lower`, `overwrite`, `incremental`, `cluster_terms` and
  `layered_search`.
- `PRAGMA drop_fts_index(table)` drops the schema and the triggers.
- `PRAGMA create_fts_boolean_query_macros(table)` adds the macros for JSON queries to a layered index.

## The index

The schema `fts_<schema>_<table>` has:

| Object | When | Content |
| --- | --- | --- |
| `docs`, `fields`, `terms`, `dict`, `stats`, `stopwords` | always | documents, postings, dictionary, statistics |
| `index_metadata` | always | format version (4), options, fingerprint of the analyzer |
| `tokenize`, `analyze_text`, `match_bm25` | always | the analyzer and the plain search |
| `raw_dict`, `term_stats`, `term_stats_by_len`, `term_grams`, `term_prefixes`, `raw_term_grams` | layered | what expands the terms of a query; `terms` also has positions |
| `search_layered_bm25`, `match_layered_bm25` | layered | modes standard, autocomplete, phrase, phrase_prefix, near, wildcard and regex |
| `search_layered_bm25_query`, `match_layered_bm25_query` | layered, with `json` loaded | Boolean queries in JSON |
| `__terms_storage` | incremental and clustered, not layered | the rows behind the view `terms` |

An incremental index has triggers named `__fts_<index schema>_ai_*` (after insert) and `_ad_*` (after
delete) on the table. It needs an id column that is `NOT NULL`, and storage version v2.0.0 in a
database file. As in DuckDB, `UPDATE` does not change the index: delete the row and insert the new
one instead. Other indexes are a snapshot of the table.

## Acceptance

1. `stem` gives DuckDB's bytes for all names (`scripts/snowball-differential.py`).
2. The extension's own tests pass, with DuckDB's runner as the reference.
3. The generated tables, views, macros and triggers have the same text in both engines, for all
   combinations of options.
4. Each engine opens the index the other made, searches it with the same scores, and keeps it up to
   date with inserts and deletes (`scripts/fts-compatibility.py`).
5. Random documents and queries give the same results in all modes.
6. Creating, changing and searching an index is as fast as in DuckDB.

The results are in [Extensions of DuckDB 2.0.1](v2.0-extensions.md#fts).

## Usage

```sql
LOAD fts;
CREATE TABLE documents(id INTEGER NOT NULL, body VARCHAR);
INSERT INTO documents VALUES (1, 'a duck swims'), (2, 'a bird flies');
PRAGMA create_fts_index('documents', 'id', 'body', incremental = true);
SELECT id, score
FROM (SELECT id, fts_main_documents.match_bm25(id, 'duck') AS score FROM documents)
WHERE score IS NOT NULL ORDER BY score DESC;
```

The subquery is needed: `match_bm25` can raise an error, so DuckDB does not let `WHERE` use its alias.

## Bundled installation and developer workflow

The first-party implementation remains in the roastedDuck monorepo and ships in
normal engine builds. See the [extension inventory](../extensions/README.md) and
[user loading guide](../website/docs/extensions.md). `LOAD` by its bundled name
requires neither an install step nor an external binary. Bare `INSTALL` and
`FORCE INSTALL` are idempotent acknowledgements and do not load the implementation,
create a cache, or contact a repository. Explicit `FROM`/`VERSION` overrides for
these bundled names are rejected with engine-upgrade guidance. Explicit file paths
and other extension names retain their existing loader behavior.

This distribution policy is intentional: independently updating a binary cannot
replace Rust engine integration. It corrects the previous installer path that
could download an unused C++ artifact despite built-in loading. SQL/search
algorithms and their pinned contracts are unchanged. The reproducible developer
journey check is `scripts/extension-smoke.py`; it executes the documented examples,
checks install/load discovery and lifecycle, and retains expected persistence
errors. It does not replace the full compatibility suites above.
