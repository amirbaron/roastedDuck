-- Reads the files write.sql wrote into @DIR@. scripts/format-tests/run.sh runs it with each engine
-- on the files of each engine; every output must equal C++ 2.0.1 reading its own files.
-- one thread: floating-point sums do not depend on the order threads finish in
SET threads = 1;
.print '-- parquet contents'
CREATE MACRO pq_summary(file_path) AS TABLE
    SELECT count(*) AS n, sum(id) AS ids, sum(big) AS bigs, count(s) AS ss,
           md5(string_agg(s, ',' ORDER BY id)) AS s_md5, sum(d) AS ds, sum(f) AS fs, min(dt) AS dt0,
           max(dt) AS dt1, min(ts) AS ts0, max(ts) AS ts1, max(tstz) AS tstz1, max(tm) AS tm1,
           count(*) FILTER (WHERE b) AS bs, sum(l[1]) AS l1, count(l[3]) AS l3, sum(st.a) AS sta,
           md5(string_agg(st.b, ',' ORDER BY id)) AS stb, sum(m['k']) AS mk, sum(m['j']) AS mj,
           sum(dec) AS decs, sum(hdec) AS hdecs, sum(h) AS hs, md5(string_agg(iv::VARCHAR, ',' ORDER BY id)) AS ivs,
           md5(string_agg(bl::VARCHAR, ',' ORDER BY id)) AS bls, sum(ut) AS uts,
           count(*) FILTER (WHERE isnan(nanv)) AS nans, sum(nanv) FILTER (WHERE NOT isnan(nanv)) AS nanvs,
           count(*) FILTER (WHERE e = 'green') AS greens
    FROM read_parquet(file_path);
SELECT 'default', * FROM pq_summary('@DIR@/default.parquet');
SELECT 'zstd_rg', * FROM pq_summary('@DIR@/zstd_rg.parquet');
SELECT 'gzip', * FROM pq_summary('@DIR@/gzip.parquet');
SELECT 'snappy_v2', * FROM pq_summary('@DIR@/snappy_v2.parquet');
SELECT 'lz4', * FROM pq_summary('@DIR@/lz4.parquet');
SELECT 'brotli', * FROM pq_summary('@DIR@/brotli.parquet');
SELECT 'uncompressed_nodict', * FROM pq_summary('@DIR@/uncompressed_nodict.parquet');
SELECT 'small_pages', * FROM pq_summary('@DIR@/small_pages.parquet');
SELECT 'no_index_no_bloom', * FROM pq_summary('@DIR@/no_index_no_bloom.parquet');

.print '-- parquet schema and metadata'
SELECT name, type, converted_type, logical_type, repetition_type, num_children, duckdb_type
FROM parquet_schema('@DIR@/default.parquet') ORDER BY ALL;
SELECT row_group_id, column_id, path_in_schema, type, num_values, compression, encodings,
       stats_min, stats_max, stats_null_count, stats_min_value, stats_max_value,
       bloom_filter_offset IS NOT NULL AS has_bloom, column_index_offset IS NOT NULL AS has_column_index,
       offset_index_offset IS NOT NULL AS has_offset_index
FROM parquet_metadata('@DIR@/zstd_rg.parquet') ORDER BY row_group_id, column_id;
SELECT file_name LIKE '%small_pages.parquet', num_rows, num_row_groups, format_version
FROM parquet_file_metadata('@DIR@/small_pages.parquet');
SELECT compression, count(*) FROM parquet_metadata('@DIR@/brotli.parquet') GROUP BY ALL ORDER BY ALL;
SELECT encodings, count(*) FROM parquet_metadata('@DIR@/snappy_v2.parquet') GROUP BY ALL ORDER BY ALL;
SELECT encodings, count(*) FROM parquet_metadata('@DIR@/uncompressed_nodict.parquet') GROUP BY ALL ORDER BY ALL;
SELECT count(*) FILTER (WHERE column_index_offset IS NOT NULL), count(*) FILTER (WHERE bloom_filter_offset IS NOT NULL)
FROM parquet_metadata('@DIR@/no_index_no_bloom.parquet');
SELECT key, value FROM parquet_kv_metadata('@DIR@/kv.parquet') ORDER BY ALL;
SELECT name, field_id FROM parquet_schema('@DIR@/field_ids.parquet') ORDER BY ALL;
SELECT count(*), sum(id) FROM read_parquet('@DIR@/empty.parquet');

.print '-- parquet filters, bloom filters and page index'
SELECT count(*), sum(id) FROM '@DIR@/bloom.parquet' WHERE s = '3x';
SELECT count(*) FROM '@DIR@/bloom.parquet' WHERE s = 'not there';
SELECT count(*) FROM '@DIR@/bloom.parquet' WHERE iv = INTERVAL 3 DAY + INTERVAL 3 HOUR;
SELECT count(*), sum(id) FROM '@DIR@/bloom.parquet' WHERE s IN ('1x', '5x') AND id BETWEEN 1000 AND 9000;
SELECT bloom_filter_excludes FROM parquet_bloom_probe('@DIR@/bloom.parquet', 's', '3x') ORDER BY row_group_id;
SELECT bloom_filter_excludes FROM parquet_bloom_probe('@DIR@/bloom.parquet', 's', 'zz') ORDER BY row_group_id;
SELECT count(*), sum(big) FROM '@DIR@/small_pages.parquet' WHERE id BETWEEN 12345 AND 12999;
SELECT count(*), sum(id) FROM '@DIR@/small_pages.parquet' WHERE big % 7 = 0 AND id > 29000;
SELECT count(*) FROM '@DIR@/zstd_rg.parquet' WHERE dt = DATE '2020-02-01';
SELECT count(*) FROM '@DIR@/default.parquet' WHERE id + 1 > 29990;

.print '-- parquet special columns'
SELECT typeof(ts), min(ts), max(ts), count(*) FROM '@DIR@/int96.parquet' GROUP BY ALL;
SELECT typeof(n), count(n), count(*) FROM '@DIR@/null_column.parquet' GROUP BY ALL;
SELECT typeof(v), count(*), sum(v.a::BIGINT), md5(string_agg(v.b::VARCHAR, ',' ORDER BY id)),
       sum(v.c[2]::BIGINT) FROM '@DIR@/variant.parquet' GROUP BY ALL;
SELECT typeof(v), count(*), sum(v.a::BIGINT), md5(string_agg(v::VARCHAR, ',' ORDER BY id))
FROM '@DIR@/variant_unshredded.parquet' GROUP BY ALL;
SELECT name, type FROM parquet_schema('@DIR@/variant.parquet') ORDER BY ALL;
SELECT name, type FROM parquet_schema('@DIR@/variant_unshredded.parquet') ORDER BY ALL;

.print '-- csv'
SELECT * FROM sniff_csv('@DIR@/default.csv');
SELECT count(*), sum(id), md5(string_agg(s, ',' ORDER BY id)), sum(d), min(dt), max(ts), count(*) FILTER (WHERE b),
       sum(dec), md5(string_agg(bl::VARCHAR, ',' ORDER BY id)) FROM '@DIR@/default.csv';
SELECT Delimiter, Quote, Escape, HasHeader, Columns FROM sniff_csv('@DIR@/pipe.csv');
SELECT count(*), sum(column0), max(column4) FROM read_csv('@DIR@/pipe.csv');
SELECT count(*), sum(id), md5(string_agg(s, ',' ORDER BY id)), count(d) FROM read_csv('@DIR@/quoting.csv',
    delim = ';', escape = '\', nullstr = 'N/A');
SELECT count(*), md5(string_agg(s, ',' ORDER BY id)) FROM read_csv('@DIR@/quoting.csv');
SELECT count(*), min(dt), max(ts) FROM read_csv('@DIR@/formats.csv', dateformat = '%d/%m/%Y',
    timestampformat = '%Y%m%d %H%M%S');
SELECT typeof(dt), typeof(ts) FROM '@DIR@/formats.csv' LIMIT 1;
SELECT count(*), sum(id), sum(d) FROM read_csv('@DIR@/multibyte.csv', delim = '||');
SELECT Delimiter, Columns FROM sniff_csv('@DIR@/multibyte.csv', delim = '||');
SELECT count(*), md5(string_agg(s, ',' ORDER BY id)) FROM '@DIR@/no_comment.csv';
SELECT count(*), sum(id), sum(d) FROM '@DIR@/gzip.csv.gz';
SELECT count(*), sum(id), sum(d) FROM '@DIR@/zstd.csv.zst';
SELECT NewLineDelimiter, Columns FROM sniff_csv('@DIR@/crlf.csv');
SELECT count(*), sum(id) FROM '@DIR@/crlf.csv';
SELECT Quote, Columns FROM sniff_csv('@DIR@/force_quote.csv');
SELECT count(*), md5(string_agg(s, ',' ORDER BY id)) FROM '@DIR@/force_quote.csv';

.print '-- json'
DESCRIBE SELECT * FROM '@DIR@/default.json';
SELECT count(*), sum(id), md5(string_agg(s, ',' ORDER BY id)), sum(d), min(dt), max(ts), max(tstz),
       count(*) FILTER (WHERE b), sum(l[1]), sum(st.a), sum(m['k']), sum(dec), sum(hdec), sum(h),
       md5(string_agg(bl::VARCHAR, ',' ORDER BY id)), count(*) FILTER (WHERE e = 'green')
FROM '@DIR@/default.json';
SELECT count(*), sum(id), sum(l[2]), md5(string_agg(st.b, ',' ORDER BY id)) FROM read_json('@DIR@/array.json');
DESCRIBE SELECT * FROM read_json('@DIR@/formats.json', dateformat = '%d/%m/%Y', timestampformat = '%Y-%m-%d %H:%M');
SELECT count(*), min(dt), max(ts) FROM read_json('@DIR@/formats.json', dateformat = '%d/%m/%Y',
    timestampformat = '%Y-%m-%d %H:%M');
SELECT count(*), sum(id) FROM '@DIR@/gzip.json.gz';
