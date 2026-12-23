-- Queries whose answers depend on the platform: the width of `long double`, the C library's
-- mathematics and the order of the C++ library's hash maps. The corpus job of ci.yml runs them in
-- DuckDB's official shell and in roastedDuck's, whose outputs have to be the same.
SET threads = 1;
CREATE TABLE wide AS SELECT unnest([9007199254740992, 1, 0])::HUGEINT AS n, unnest([1, 1, 1]) AS g;
-- An average without groups is computed as sum / count, in DOUBLE.
SELECT 'ungrouped', printf('%.17g', avg(n)), printf('%.17g', avg(n::DECIMAL(38, 3))), printf('%.17g', avg(n::BIGINT)) FROM wide;
SELECT 'grouped', printf('%.17g', avg(n)), printf('%.17g', avg(n::DECIMAL(38, 3))), printf('%.17g', avg(n::BIGINT)) FROM wide GROUP BY g;
SELECT 'list', printf('%.17g', list_avg(list(n))), printf('%.17g', list_avg(list(n::DECIMAL(38, 3)))) FROM wide;
SELECT 'window', printf('%.17g', avg(n) OVER ()), printf('%.17g', avg(n::DECIMAL(38, 3)) OVER ()) FROM wide;
SELECT 'uneven', g, printf('%.17g', avg(h)), printf('%.17g', avg(h::DECIMAL(38, 7)))
FROM (SELECT i % 7 AS g, (hash(i) % 100000000000000000)::HUGEINT * (i + 1) AS h FROM range(1000) t(i)) GROUP BY g ORDER BY g;
-- Mathematics.
CREATE TABLE points AS SELECT i, (hash(i) % 1000003) / 1000.0::DOUBLE + 0.1 AS x FROM range(400) t(i);
SELECT i, printf('%.17g %.17g %.17g %.17g', sin(x), cos(x), tan(x), atan(x)) FROM points ORDER BY i;
SELECT i, printf('%.17g %.17g %.17g %.17g', ln(x), log10(x), log2(x), sqrt(x)) FROM points ORDER BY i;
SELECT i, printf('%.17g %.17g %.17g %.17g', exp(x / 10), pow(x, 1.7), gamma(x / 10 + 1), lgamma(x)) FROM points ORDER BY i;
SELECT i, printf('%.17g %.17g %.17g %.17g', asin(x / 2000), acos(x / 2000), atan2(x, i), sinh(x / 10)) FROM points ORDER BY i;
SELECT printf('%.17g %.17g %.17g %.17g', stddev(x), var_pop(x), skewness(x), kurtosis(x)) FROM points;
SELECT printf('%.17g %.17g %.17g %.17g', corr(x, i), covar_pop(x, i), regr_slope(x, i), regr_r2(x, i)) FROM points;
SELECT printf('%.17g %.17g %.17g', entropy(i % 9), geomean(x), approx_quantile(x, 0.3)) FROM points;
SELECT x::FLOAT, x::DECIMAL(18, 9), (x * 1e15)::BIGINT, (x * 1e30)::HUGEINT FROM points ORDER BY i LIMIT 50;
-- Sums of products over lists of each length, whose rounding depends on how the compiler groups
-- the loops.
CREATE TABLE vectors AS
SELECT n, list(p.x ORDER BY p.i) AS a, list(q.x ORDER BY q.i) AS b
FROM range(1, 60) l(n), points p, points q WHERE p.i < n AND q.i = p.i + 100 GROUP BY n;
SELECT n, printf('%.17g %.17g', list_inner_product(a, b), list_distance(a, b)),
  printf('%.17g %.17g', list_cosine_similarity(a, b), list_cosine_distance(a, b)) FROM vectors ORDER BY n;
SELECT n, list_inner_product(a::FLOAT[], b::FLOAT[]), list_distance(a::FLOAT[], b::FLOAT[]),
  list_cosine_similarity(a::FLOAT[], b::FLOAT[]) FROM vectors ORDER BY n;
SELECT i, array_cross_product([x, x / 3, x / 7]::DOUBLE[3], [x / 11, x / 13, x]::DOUBLE[3]),
  array_cross_product([x, x / 3, x / 7]::FLOAT[3], [x / 11, x / 13, x]::FLOAT[3]) FROM points ORDER BY i LIMIT 50;
-- Interpolation.
SELECT i % 7, printf('%.17g %.17g', quantile_cont(x, 0.37), mad(x)), quantile_cont(x, [0.1, 0.77]),
  printf('%.17g %.17g', skewness(x), kurtosis(x)), printf('%.17g', regr_intercept(x, i)) FROM points GROUP BY ALL ORDER BY ALL;
SELECT i, fill(CASE WHEN i % 3 = 0 THEN x END) OVER (ORDER BY i) FROM points ORDER BY i LIMIT 50;
SELECT i, INTERVAL (i) MONTH * x, INTERVAL (i) DAY * (x / 1000) FROM points ORDER BY i LIMIT 50;
SELECT approx_count_distinct(x), jaro_winkler_similarity('platform', 'plattform') FROM points;
-- The order of hash maps.
SELECT n, list_distinct([(i * 7919) % 1000 FOR i IN range(n)]), list_distinct([('k' || (i * 31) % 97) FOR i IN range(n)])
FROM range(1, 40) l(n) ORDER BY n;
SELECT list_distinct([0.5, 1.5, 2.25, 1e10, -3]), list_distinct([DATE '2020-01-01', DATE '1999-12-31', DATE '2024-02-29']);
SELECT mode(i % 5), histogram(i % 5), list_distinct([5, 3, 9, 1, 3, 7]), list_unique(['b', 'a', 'c']) FROM points;
SELECT list_intersect([5, 3, 9, 1], [9, 1, 5]), list_aggregate(['x', 'y', 'z', 'y'], 'histogram');
SELECT list_distinct(list(i * 7919 % 100003)) FROM range(3000) t(i);
COPY points TO '/dev/null' (FORMAT csv, no_such_option 1);
SELECT * FROM read_csv('no-such-file.csv', no_such_option = 1);
SELECT * FROM read_parquet('no-such-file.parquet', no_such_option = 1);
SET no_such_setting = 1;
SELECT no_such_function(1);
-- The order of the keys in an error's JSON.
SET errors_as_json = true;
SELECT no_such_column FROM points;
SELECT p.i, q.no_such_column FROM points p, points q;
SELECT * FROM no_such_table;
SELECT * FROM no_such_schema.points;
SELECT no_such_function(1);
SELECT sin('a', 'b');
SELECT 1 +;
SELECT 'a'::INTEGER;
