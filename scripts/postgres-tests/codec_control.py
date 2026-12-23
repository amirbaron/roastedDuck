#!/usr/bin/env python3
"""Compare the values and types of columns with C++ over an owned real PostgreSQL server."""
import argparse
import csv
import hashlib
import io
import json
from pathlib import Path
import subprocess

from cluster import Cluster, DATABASE


CASES = [
    ('numbers', "SELECT true b, '-32768'::int2 s, '-2147483648'::int4 i, '-9223372036854775808'::int8 n, 4294967295::oid o, 42.01::real f, -42.01::double precision d", ''),
    ('bytes', "SELECT 'x  '::char(4) c, E'x\\t '::char(4) tab, 'héllo 🦆'::text t, decode('0001ff5c','hex') b, '{\"x\":42}'::json j, '{\"x\":42}'::jsonb jb, 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid u", ''),
    ('dates', "SELECT '0001-01-01 BC'::date a, '1969-12-31'::date b, 'infinity'::date c, '-infinity'::date d, '24:00:00'::time e, '12:45:01.123456+05:45'::timetz f, '1969-12-31 23:59:59.999999'::timestamp g, '2021-03-01 12:45:01+05:45'::timestamptz h, '-infinity'::timestamp i, '2 months -3 days 04:05:06.123456'::interval j", ''),
    ('decimals', "SELECT 99999999999999999999999999999999999999::numeric(38,0) a, -0.12345678901234567890123456789012345678::numeric(38,38) b, 0.000000000001::numeric(18,12) c, -12345.67::numeric(10,2) d, 'NaN'::numeric(12,3) e, 0::numeric(4,2) f", ''),
    ('unbounded', "SELECT 123456789.123456789::numeric a, 0.000000000000000000001::numeric b, -123.45::numeric c, 'NaN'::numeric d, 'Infinity'::numeric e, '-Infinity'::numeric f, 1234567890123456789012345678901234567890::numeric(40,0) g", ''),
    ('numeric-text', "SELECT 123456789.123456789::numeric a, 'NaN'::numeric b, 1234567890123456789012345678901234567890::numeric(40,0) c", 'SET pg_numeric_as_varchar=true;'),
    ('arrays', "SELECT ARRAY[1,NULL,-2]::integer[] a, ARRAY[]::text[] b, ARRAY['é','a,b',NULL]::text[] c, ARRAY[1.25,-3.5]::numeric(8,2)[] d, '[0:1]={7,8}'::integer[] e", ''),
    ('array-fallback', "SELECT ARRAY['[1,3)'::int4range,NULL] a, ARRAY['1.2.3.4'::inet] b", ''),
    ('array-text', "SELECT '{{1,NULL},{-2,3}}'::integer[] a, ARRAY['é','a,b',NULL]::text[] b", 'SET pg_array_as_varchar=true;'),
    ('geometric', "SELECT '(1.25,-2.5)'::point a, '{1,2,3}'::line b, '[(1,2),(3,4)]'::lseg c, '(1,2),(3,4)'::box d, '[(1,2),(3,4)]'::path e, '((1,2),(3,4),(5,6))'::polygon f, '<(1,2),3>'::circle g", ''),
    ('fallback', "SELECT '192.168.1.1/24'::inet a, '0101'::bit(4) b, '[1,9)'::int4range c, 'aa:bb:cc:dd:ee:ff'::macaddr d", ''),
    ('custom', "SELECT 'happy'::mood a, ROW(42,'héllo','sad'::mood)::pair b, ARRAY['happy','sad']::mood[] c", ''),
    # Without what cannot be read as text.
    ('readable-dates', "SELECT '1969-12-31'::date b, 'infinity'::date c, '-infinity'::date d, '24:00:00'::time e, '12:45:01.123456+05:45'::timetz f, '1969-12-31 23:59:59.999999'::timestamp g, '2021-03-01 12:45:01+05:45'::timestamptz h, '-infinity'::timestamp i, '2 months 3 days'::interval j", ''),
    ('readable-decimals', "SELECT 99999999999999999999999999999999999999::numeric(38,0) a, -0.12345678901234567890123456789012345678::numeric(38,38) b, 0.000000000001::numeric(18,12) c, -12345.67::numeric(10,2) d, 0::numeric(4,2) f", ''),
    ('readable-arrays', "SELECT ARRAY[1,NULL,-2]::integer[] a, ARRAY[]::text[] b, ARRAY['é','a,b',NULL]::text[] c, ARRAY[1.25,-3.5]::numeric(8,2)[] d", ''),
    ('readable-custom', "SELECT 'happy'::mood a, ROW(42,'héllo','sad'::mood)::pair b, '(1.25,-2.5)'::point c", ''),
    ('nulls', "SELECT NULL::integer a, NULL::numeric(38,2) b, NULL::integer[] c, NULL::pair d", ''),
]


# DuckDB does not read all of these in the text format. Then both engines have to say the same.
NOT_AS_TEXT = {'dates', 'decimals', 'arrays', 'array-fallback', 'geometric', 'custom'}


def literal(value):
    return "'" + value.replace("'", "''") + "'"


def run(binary, sql, environment):
    return subprocess.run([str(binary.resolve()), '-batch', '-bail', '-csv', '-noheader', '-nullvalue', '__NULL__', '-init', '/dev/null', ':memory:'],
                          input=sql, env=environment, text=True, capture_output=True, timeout=40)


def rows(result):
    return list(csv.reader(io.StringIO(result.stdout)))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ['cli', 'oracle', 'extension', 'out']:
        parser.add_argument('--'+name, required=True, type=Path)
    args = parser.parse_args()
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    results = []
    with Cluster(out/'cluster') as cluster:
        cluster.reset()
        cluster.sql("CREATE TYPE mood AS ENUM ('sad','ok','happy'); CREATE TYPE pair AS (number integer, label text, feeling mood);", database=DATABASE)
        for mode, protocol in [(mode, protocol) for mode in ['table', 'query'] for protocol in ['binary', 'text']]:
            for case, query, setting in CASES:
                name = '-'.join([mode, protocol, case])
                cluster.sql("DROP VIEW IF EXISTS codec_case; CREATE VIEW codec_case AS " + query, database=DATABASE)
                statement = 'SELECT * FROM p.public.codec_case' if mode == 'table' else f"SELECT * FROM postgres_query('p',{literal(query)})"
                secrets = out/'secrets'/name
                secrets.mkdir(parents=True)
                runs = {}
                for engine, binary in [('cpp', args.oracle), ('rust', args.cli)]:
                    load = f'LOAD {literal(str(args.extension.resolve()))};' if engine == 'cpp' else 'LOAD postgres;'
                    setup = f"SET secret_directory={literal(str(secrets))}; {load} SET TimeZone='UTC'; SET pg_use_text_protocol={str(protocol == 'text').lower()}; {setting} ATTACH 'dbname=postgresscanner' AS p(TYPE postgres);"
                    for kind, sql in [('values', statement), ('types', 'DESCRIBE ' + statement)]:
                        runs[engine, kind] = run(binary, f'{setup} {sql};', cluster.environment)
                        (out/f'{name}.{engine}.{kind}.stdout').write_text(runs[engine, kind].stdout)
                        (out/f'{name}.{engine}.{kind}.stderr').write_text(runs[engine, kind].stderr)
                equal = {kind: rows(runs['cpp', kind]) == rows(runs['rust', kind]) for kind in ['values', 'types']}
                passed = all(result.returncode == 0 for result in runs.values())
                if protocol == 'text' and case in NOT_AS_TEXT:
                    texts = [(runs[engine, 'values'].returncode, runs[engine, 'values'].stderr) for engine in ['cpp', 'rust']]
                    passed = texts[0] == texts[1]
                passed &= all(equal.values())
                results.append(dict(name=name, exits={'-'.join(key): result.returncode for key, result in runs.items()}, equal=equal, passed=passed))
                print(json.dumps(results[-1]), flush=True)
    report = dict(cases=results, server_stopped=json.loads((out/'cluster/cluster.json').read_text())['server_stopped'],
                  sha256={name: hashlib.sha256(getattr(args, name).read_bytes()).hexdigest() for name in ['cli', 'oracle', 'extension']})
    (out/'verification.json').write_text(json.dumps(report, indent=2)+'\n')
    if not report['server_stopped'] or not all(r['passed'] for r in results):
        raise SystemExit(1)


if __name__ == '__main__':
    main()
