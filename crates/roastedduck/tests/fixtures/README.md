`index_0-9-1.db.gz` is DuckDB 1.5.6's unchanged `data/storage/index_0-9-1.db.gz`
fixture, written by DuckDB v0.9.1 with 64-bit pointers and vector size 2048.
It contains primary-key, unique, foreign-key and explicit ART indexes. The source
and creation SQL are preserved in upstream
`test/sql/index/art/storage/test_art_duckdb_versions.test` (DuckDB MIT license).
The compressed fixture is 3.3 KB; tests expand it only in their temporary directory.

`variant_statistics_2.0.1.db.gz` was written by DuckDB 2.0.1 with one shredded and one
unshredded VARIANT row group, of which its table statistics cover only the first:

```sql
ATTACH 'variant.db' AS g (ROW_GROUP_SIZE 2048, BLOCK_SIZE 16384, STORAGE_VERSION 'v1.5.0');
USE g;
SET variant_minimum_shredding_size = 1000;
CREATE TABLE t AS
SELECT i AS id, {'a': i}::VARIANT AS v, {'w': i::VARIANT} AS s FROM range(2500) r(i);
CHECKPOINT g;
```
