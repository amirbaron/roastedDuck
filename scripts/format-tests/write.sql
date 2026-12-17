-- Writes one file per format variant into @DIR@ (scripts/format-tests/run.sh replaces @DIR@).
-- Every query is deterministic, so the files of C++ DuckDB 2.0.1 and roastedDuck can be
-- compared byte for byte.
SET threads = 1;
SET preserve_insertion_order = true;

CREATE TABLE t AS
SELECT
    i::INTEGER AS id,
    i::BIGINT * 1000003 AS big,
    (i % 7)::VARCHAR || 'x' AS s,
    CASE WHEN i % 5 = 0 THEN NULL ELSE i * 0.5 END::DOUBLE AS d,
    (i % 11)::FLOAT / 4 AS f,
    DATE '2020-01-01' + (i % 400)::INTEGER AS dt,
    TIMESTAMP '2020-01-01 00:00:00' + to_seconds(i * 37) AS ts,
    (TIMESTAMPTZ '2021-06-01 12:00:00+00' + to_seconds(i)) AS tstz,
    TIME '01:02:03' + to_seconds(i % 3600) AS tm,
    (i % 3 = 0) AS b,
    [i, i + 1, NULL] AS l,
    {'a': i, 'b': 'v' || (i % 10)} AS st,
    MAP {'k': i, 'j': -i} AS m,
    (i * 1.25)::DECIMAL(18, 3) AS dec,
    (i * 7.5)::DECIMAL(38, 10) AS hdec,
    (i::HUGEINT * 1000000000000000) AS h,
    INTERVAL (i % 30) DAY + INTERVAL (i % 7) HOUR AS iv,
    ('\x' || lpad(to_hex(i % 256), 2, '0'))::BLOB AS bl,
    (i % 4)::UTINYINT AS ut,
    CASE WHEN i % 1000 = 0 THEN 'NaN'::DOUBLE ELSE i / 3 END::DOUBLE AS nanv,
    CASE i % 3 WHEN 0 THEN 'red' WHEN 1 THEN 'green' ELSE 'blue' END::ENUM('red', 'green', 'blue') AS e
FROM range(30000) r(i);

-- Parquet: codecs, versions, dictionary, page index, bloom filters
COPY t TO '@DIR@/default.parquet';
COPY t TO '@DIR@/zstd_rg.parquet' (COMPRESSION zstd, ROW_GROUP_SIZE 5000);
COPY t TO '@DIR@/gzip.parquet' (COMPRESSION gzip);
COPY t TO '@DIR@/snappy_v2.parquet' (COMPRESSION snappy, PARQUET_VERSION v2);
COPY t TO '@DIR@/lz4.parquet' (COMPRESSION lz4_raw);
COPY t TO '@DIR@/brotli.parquet' (COMPRESSION brotli);
COPY t TO '@DIR@/uncompressed_nodict.parquet' (COMPRESSION uncompressed, DICTIONARY_SIZE_LIMIT 1);
COPY t TO '@DIR@/small_pages.parquet' (DATA_PAGE_SIZE_LIMIT 4096, WRITE_PAGE_INDEX true);
COPY t TO '@DIR@/no_index_no_bloom.parquet' (WRITE_PAGE_INDEX false, WRITE_BLOOM_FILTER false);
COPY (SELECT id, s, iv FROM t ORDER BY id) TO '@DIR@/bloom.parquet'
    (ROW_GROUP_SIZE 2048, BLOOM_FILTER_FALSE_POSITIVE_RATIO 0.01);
COPY (SELECT id, ts FROM t) TO '@DIR@/int96.parquet' (WRITE_TIMESTAMP_AS_INT96 true);
-- (A NULL-typed column needs 2.0's NULL type in the binder, which roastedDuck does not have yet.)
COPY (SELECT NULL::INTEGER AS n, id FROM t) TO '@DIR@/null_column.parquet';
COPY (SELECT {'a': id, 'b': s, 'c': [id, big]}::VARIANT AS v, id FROM t) TO '@DIR@/variant.parquet';
COPY (SELECT {'a': id, 'b': s}::VARIANT AS v, id FROM t) TO '@DIR@/variant_unshredded.parquet'
    (SHREDDING {'v': 'NULL'});
COPY (SELECT id, s, b FROM t) TO '@DIR@/kv.parquet' (KV_METADATA {'origin': 'format-tests', 'n': 42});
COPY (SELECT id, s, b FROM t) TO '@DIR@/field_ids.parquet' (FIELD_IDS {'id': 10, 's': 11, 'b': 12});
COPY (SELECT id, s FROM t WHERE false) TO '@DIR@/empty.parquet';

-- CSV: dialects, compression, formats
COPY (SELECT id, s, d, dt, ts, b, dec, bl FROM t) TO '@DIR@/default.csv';
COPY (SELECT id, s, d, dt, ts FROM t) TO '@DIR@/pipe.csv' (DELIMITER '|', QUOTE '''', HEADER false);
COPY (SELECT id, s || '#,"' AS s, d FROM t) TO '@DIR@/quoting.csv' (DELIMITER ';', ESCAPE '\', NULLSTR 'N/A');
COPY (SELECT id, s, dt, ts FROM t) TO '@DIR@/formats.csv' (DATEFORMAT '%d/%m/%Y', TIMESTAMPFORMAT '%Y%m%d %H%M%S');
COPY (SELECT id, s, d FROM t) TO '@DIR@/multibyte.csv' (DELIMITER '||');
COPY (SELECT id, s || '#x' AS s FROM t) TO '@DIR@/no_comment.csv' (COMMENT '');
COPY (SELECT id, s, d FROM t) TO '@DIR@/gzip.csv.gz' (COMPRESSION gzip);
COPY (SELECT id, s, d FROM t) TO '@DIR@/zstd.csv.zst' (COMPRESSION zstd);
COPY (SELECT id, s FROM t) TO '@DIR@/crlf.csv' (NEW_LINE '\r\n');
COPY (SELECT id, s FROM t) TO '@DIR@/force_quote.csv' (FORCE_QUOTE (s));

-- JSON: newline-delimited and array, nested values, formats
COPY (SELECT id, s, d, dt, ts, tstz, b, l, st, m, dec, hdec, h, bl, e FROM t) TO '@DIR@/default.json';
COPY (SELECT id, s, l, st FROM t) TO '@DIR@/array.json' (ARRAY true);
COPY (SELECT id, dt, ts FROM t) TO '@DIR@/formats.json' (DATEFORMAT '%d/%m/%Y', TIMESTAMPFORMAT '%Y-%m-%d %H:%M');
COPY (SELECT id, s FROM t) TO '@DIR@/gzip.json.gz' (FORMAT json, COMPRESSION gzip);
