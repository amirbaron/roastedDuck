#!/usr/bin/env python3
"""Compare the vss extension of roastedDuck with DuckDB's official one.

  catalog   settings, functions, options and their errors
  search    scans, filters, min_by and joins over an index that random statements change
  exchange  an index in a database file, searched and changed in turns by both engines, with its
            last changes in the file or in the WAL

Each case is a script of SQL that both engines run with one thread, because the graph depends on the
order of the insertions. Their output and errors must be equal. Usage:
  python3 scripts/vss-compatibility.py --oracle duckdb --extensions DIR --roastedduck CLI --out DIR
"""
import argparse
from pathlib import Path
import random
import shutil
import subprocess
from typing import NamedTuple

METRICS = {
    'l2sq': ('array_distance', '<->'),
    'cosine': ('array_cosine_distance', '<=>'),
    'ip': ('array_negative_inner_product', '<#>'),
}
INFO = ('SELECT index_name, metric, dimensions, count, capacity, approx_memory_usage, levels, levels_stats '
        'FROM pragma_hnsw_index_info() ORDER BY ALL;')
CATALOG = """
SELECT name, value, description, input_type, scope FROM duckdb_settings() WHERE name LIKE 'hnsw%' ORDER BY ALL;
SELECT function_name, function_type, parameters, parameter_types, return_type, macro_definition FROM duckdb_functions()
    WHERE function_name LIKE '%hnsw%' OR function_name LIKE 'vss%' ORDER BY ALL;
CREATE TABLE t(id INTEGER, v FLOAT[3], w FLOAT[3], d DOUBLE[3], l FLOAT[], CHECK (id > 0));
CREATE INDEX a ON t USING HNSW (v);
"""


def quote(value):
    return "'" + str(value).replace("'", "''") + "'"


class Shape(NamedTuple):
    """What the vectors of a case look like."""
    size: int
    metric: str
    # DuckDB's operators fail for some NULL vectors, depending on the plan, so they get none.
    nulls: bool

    @classmethod
    def random(cls, chooser, sizes):
        return cls(chooser.choice(sizes), chooser.choice(list(METRICS)), chooser.random() < 0.5)


def component(chooser):
    return chooser.choice([0, 1, -1, 0.5, 3]) if chooser.random() < 0.2 else round(chooser.gauss(0, 1), 3)


def vector(chooser, size):
    return '[' + ', '.join(str(component(chooser)) for _ in range(size)) + f']::FLOAT[{size}]'


def insert(chooser, shape, first, count):
    rows = []
    for number in range(first, first + count):
        value = 'NULL' if shape.nulls and chooser.random() < 0.01 else vector(chooser, shape.size)
        rows.append(f"({number}, {number % 7}, 'item {number % 50}', {value})")
    return 'INSERT INTO items VALUES ' + ', '.join(rows) + ';'


def options(chooser, metric):
    chosen = {}
    if metric != 'l2sq' or chooser.random() < 0.3:
        chosen['metric'] = quote(metric)
    if chooser.random() < 0.4:
        chosen['M'] = chooser.choice([2, 3, 5, 16, 24])
    if chooser.random() < 0.3:
        chosen['M0'] = chooser.choice([size for size in [8, 32, 50] if size >= chosen.get('M', 16)])
    if chooser.random() < 0.3:
        chosen['ef_construction'] = chooser.choice([1, 10, 128, 300])
    if chooser.random() < 0.3:
        chosen['ef_search'] = chooser.choice([1, 5, 64, 200])
    return f" WITH ({', '.join(f'{name} = {value}' for name, value in chosen.items())})" if chosen else ''


def condition(chooser):
    return chooser.choice([
        f'grp = {chooser.randrange(8)}', f'id < {chooser.randrange(1, 400)}', f'id % 3 = {chooser.randrange(3)}',
        f'grp IN ({chooser.randrange(7)}, {chooser.randrange(7)})', f"label = 'item {chooser.randrange(60)}'",
        f"label LIKE 'item {chooser.randrange(5)}%'", f'id BETWEEN {chooser.randrange(200)} AND {chooser.randrange(400)}',
        f'id > {chooser.randrange(300)} AND grp <> {chooser.randrange(7)}', 'vec IS NOT NULL', 'grp IS NULL',
        f'id IN ({", ".join(str(chooser.randrange(400)) for _ in range(12))})',
    ])


def distance(chooser, shape, left, right):
    function, operator = METRICS[shape.metric]
    if chooser.random() < 0.5:
        left, right = right, left
    return f'({left} {operator} {right})' if not shape.nulls and chooser.random() < 0.5 else f'{function}({left}, {right})'


def search(chooser, shape):
    kind = chooser.choice(['scan', 'scan', 'filter', 'filter', 'filter', 'min_by', 'join', 'lateral', 'match', 'setting'])
    if kind == 'setting':
        return chooser.choice([f'SET hnsw_ef_search = {chooser.choice([1, 10, 100, 0, -1])};', 'RESET hnsw_ef_search;',
                               'SET hnsw_prefilter = false;', 'SET hnsw_prefilter = true;', 'RESET hnsw_prefilter;'])
    limit = chooser.choice([1, 1, 3, 10, 40])
    by = distance(chooser, shape, 'vec', vector(chooser, shape.size))
    if kind in ('scan', 'filter'):
        columns = chooser.choice(['id', '*', 'label, id', f'id, round({by}, 5) AS d', 'grp + id AS s, id', 'rowid, id', 'vec, vec[1]'])
        where = f' WHERE {condition(chooser)}' if kind == 'filter' else ''
        return f'SELECT {columns} FROM items{where} ORDER BY {by} LIMIT {limit};'
    if kind == 'min_by':
        where = f' WHERE {condition(chooser)}' if chooser.random() < 0.4 else ''
        value = chooser.choice(['id', 'items', 'label'])
        return f'SELECT min_by({value}, {by}, {limit}) FROM items{where};'
    if kind == 'join':
        return f"SELECT left_tbl.id, right_tbl.id, round(score, 5) FROM vss_join(queries, items, vec, vec, {limit}, " \
               f"metric := {quote(shape.metric)}) ORDER BY ALL;"
    if kind == 'match':
        return f"SELECT queries.id, matches FROM queries, vss_match(items, queries.vec, vec, {limit}, " \
               f"metric := {quote(shape.metric)}) ORDER BY queries.id;"
    by = distance(chooser, shape, 'items.vec', 'queries.vec')
    columns = chooser.choice(['items.id', 'items.id, items.label', f'items.id, {by} AS d', 'items.id, items.vec'])
    return f'SELECT queries.id, m.* FROM queries, LATERAL (SELECT {columns} FROM items ORDER BY {by} LIMIT {limit}) m ' \
           'ORDER BY ALL;'


def change(chooser, shape, first):
    """A statement and the number of rows that it adds."""
    kind = chooser.choice(['insert', 'insert', 'delete', 'delete', 'update', 'relabel', 'compact', 'rollback', 'clear'])
    if kind == 'insert':
        count = chooser.choice([1, 5, 60])
        return insert(chooser, shape, first, count), count
    where = condition(chooser)
    return {
        'delete': f'DELETE FROM items WHERE {where};',
        'update': f'UPDATE items SET vec = [((id * i * 7919 + {chooser.randrange(1000)}) % 1009 - 504) / 311 FOR i IN range(1, {shape.size + 1})] '
                  f'WHERE id % 50 = {chooser.randrange(50)};',
        'relabel': f"UPDATE items SET label = 'item 7' WHERE {where};",
        # It sorts vectors in an order that is up to the C++ standard library, so another index follows.
        'compact': f"PRAGMA hnsw_compact_index('near'); {INFO.replace(', levels_stats', '')} DROP INDEX near; "
                   f"CREATE INDEX near ON items USING HNSW (vec){options(chooser, shape.metric)};",
        'rollback': f'BEGIN; DELETE FROM items WHERE {where}; {insert(chooser, shape, first, 3)} ROLLBACK;',
        'clear': 'DELETE FROM items;' if chooser.random() < 0.2 else 'SELECT count(*) FROM items;',
    }[kind], 0


def setup(chooser, shape):
    parts = [f'CREATE TABLE items(id INTEGER, grp INTEGER, label VARCHAR, vec FLOAT[{shape.size}]);',
             f'CREATE TABLE queries(id INTEGER, grp INTEGER, label VARCHAR, vec FLOAT[{shape.size}]);',
             'INSERT INTO queries VALUES ' + ', '.join(f"({n}, 0, '', {vector(chooser, shape.size)})" for n in range(6)) + ';',
             insert(chooser, shape, 0, chooser.choice([0, 1, 40, 300]) or 2),
             f'CREATE INDEX near ON items USING HNSW (vec){options(chooser, shape.metric)};']
    if chooser.random() < 0.3:
        parts[3:] = reversed(parts[3:])
    return '\n'.join(parts)


def wrong_options(chooser):
    name = chooser.choice(['M', 'M0', 'ef_construction', 'ef_search', 'metric', 'oops', 'm', 'EF_SEARCH'])
    value = chooser.choice(['0', '1', '2', '-1', '3.5', "'x'", 'true', "'cosine'", "'L2SQ'", '5000000000', '100000', 'NULL'])
    columns = chooser.choice(['v', 'v', 'v', 'v, w', 'd', 'l', 'id', 'v::DOUBLE[3]', '(w)', 'missing'])
    kind = chooser.choice(['', '', '', 'UNIQUE '])
    return f'CREATE {kind}INDEX b ON t USING HNSW ({columns}) WITH ({name} = {value});'


def catalog(chooser):
    parts = [CATALOG]
    for _ in range(6):
        parts += [wrong_options(chooser), INFO, 'DROP INDEX b;']
    parts.append(chooser.choice([
        'SET hnsw_ef_search = NULL;', "SET hnsw_ef_search = 'x';", "PRAGMA hnsw_compact_index('missing');",
        'PRAGMA hnsw_compact_index(NULL);', "SELECT * FROM hnsw_index_scan('t', 'a', 1);",
        "SELECT * FROM vss_match(t, [1, 2, 3], v, 1, metric := 'oops');", "CALL pragma_hnsw_index_info();",
        'SELECT * FROM vss_join(t, t, v, w, 1, 2, 3);', "PRAGMA hnsw_compact_index(index_name := 'a');",
        'ALTER TABLE t ADD COLUMN x INTEGER;', 'ALTER TABLE t DROP COLUMN w;', 'ALTER TABLE t DROP COLUMN v;',
        'ALTER TABLE t ALTER v TYPE FLOAT[2];', 'ALTER TABLE t RENAME TO u;', 'ALTER TABLE t RENAME v TO z;']))
    return '\n'.join([*parts, INFO, "SELECT sql FROM duckdb_indexes();"])


class Engines:
    def __init__(self, args):
        self.commands = {
            'duckdb': ([args.oracle, '-unsigned'], f'SET extension_directories=[{quote(args.extensions)}]; LOAD vss;'),
            'roastedduck': ([args.roastedduck], 'LOAD vss;'),
        }
        self.out = args.out
        self.failures = 0
        self.crashes = 0

    def run(self, engine, sql, database=':memory:'):
        command, load = self.commands[engine]
        limits = "SET memory_limit='2GB'; SET threads=1; SET hnsw_enable_experimental_persistence=true;"
        done = subprocess.run([*command, '-no-agent', '-csv', '-init', '/dev/null', str(database)],
                              input=f'{load} {limits}\n{sql}', capture_output=True, text=True, timeout=600)
        return done.returncode, done.stdout, done.stderr

    def compare(self, name, sql, results):
        expected, actual = results
        if expected == actual:
            return
        self.failures += 1
        base = self.out / name
        base.with_suffix('.sql').write_text(sql)
        base.with_suffix('.duckdb.txt').write_text(''.join(map(str, expected)))
        base.with_suffix('.roastedduck.txt').write_text(''.join(map(str, actual)))
        print(f'{name}: the engines differ, see {base}.*')

    def both(self, name, sql):
        results = [self.run(engine, sql) for engine in self.commands]
        self.compare(name, sql, results)
        return results[0]


def wal(database):
    return Path(f'{database}.wal')


def copy(source, target):
    shutil.copyfile(source, target)
    wal(target).unlink(missing_ok=True)
    if wal(source).exists():
        shutil.copyfile(wal(source), wal(target))


def remove(database):
    database.unlink()
    wal(database).unlink(missing_ok=True)


def exchange(engines, chooser, name, creator, other):
    shape = Shape.random(chooser, [3, 4, 16, 100])
    keep_wal = 'SET wal_autocheckpoint = \'1TB\'; PRAGMA disable_checkpoint_on_shutdown;\n'
    in_wal = [chooser.random() < 0.5 for _ in range(4)]
    database = engines.out / f'{name}.db'
    made = engines.run(creator, f"ATTACH {quote(database)} AS made (STORAGE_VERSION 'v2.0.0'); USE made;\n"
                       + (keep_wal if in_wal[0] else '') + setup(chooser, shape) + INFO)
    assert shape.metric in made[1], f'{name}: no index was made: {made}'
    first = 300
    for turn, engine in enumerate([other, creator, other]):
        changes = []
        for _ in range(chooser.randint(1, 4)):
            statement, added = change(chooser, shape, first)
            first += added
            changes.append(statement)
            if chooser.random() < 0.2:
                changes.append('CHECKPOINT;')
        changes = (keep_wal if in_wal[turn + 1] else '') + '\n'.join(changes)
        # The same change by both engines, on copies of the file.
        copies, said = {}, []
        for writer in engines.commands:
            copies[writer] = engines.out / f'{name}-{turn}-{writer}.db'
            copy(database, copies[writer])
            said.append(engines.run(writer, changes + INFO, copies[writer]))
        if said[0][0] < 0:
            engines.crashes += 1
            copy(copies['roastedduck'], copies['duckdb'])
        else:
            engines.compare(f'{name}-{turn}-change', changes, said)
        read = INFO + '\n'.join(search(chooser, shape) for _ in range(6)) + '\nSELECT * FROM items ORDER BY id;'
        results = {}
        for reader in engines.commands:
            for writer in engines.commands:
                scratch = engines.out / f'{name}-read.db'
                copy(copies[writer], scratch)
                results[reader, writer] = engines.run(reader, read, scratch)
                remove(scratch)
        # DuckDB ends with a signal when it opens some WALs with changes of an index, also its own.
        crash = results['duckdb', 'duckdb'][0] < 0
        engines.crashes += crash
        whole = [pair for pair in results if pair[0] != 'duckdb' or not crash]
        for pair in whole[1:]:
            engines.compare(f'{name}-{turn}-{"-".join(pair)}', changes + '\n' + read, (results[whole[0]], results[pair]))
        copy(copies[engine], database)
        for left in copies.values():
            remove(left)
    remove(database)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    for name in ['oracle', 'extensions', 'roastedduck', 'out']:
        parser.add_argument('--' + name, type=Path, required=True)
    parser.add_argument('--cases', type=int, default=20, help='of each kind')
    parser.add_argument('--seed', type=int, default=1)
    parser.add_argument('--kinds', default='catalog,search,exchange')
    args = parser.parse_args()
    args.out.mkdir(parents=True)
    engines = Engines(args)
    for kind in args.kinds.split(','):
        for case in range(args.seed, args.seed + args.cases):
            chooser = random.Random(f'{kind}{case}')
            name = f'{kind}-{case}'
            if kind == 'catalog':
                engines.both(name, catalog(chooser))
            elif kind == 'search':
                shape = Shape.random(chooser, [3, 5, 8, 33])
                sql, first = [setup(chooser, shape)], 300
                for _ in range(40):
                    if chooser.random() < 0.3:
                        statement, added = change(chooser, shape, first)
                        first += added
                        sql += [statement, INFO]
                    else:
                        sql.append(search(chooser, shape))
                engines.both(name, '\n'.join(sql))
            else:
                exchange(engines, chooser, name, *chooser.sample(list(engines.commands), 2))
        print(f'{kind}: {args.cases} cases')
    print(f'{engines.failures} differences, {engines.crashes} runs that DuckDB does not survive')
    raise SystemExit(engines.failures != 0)


if __name__ == '__main__':
    main()
