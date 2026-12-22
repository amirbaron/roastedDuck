#!/usr/bin/env python3
"""Compare the fts extension of roastedDuck with DuckDB's official one.

  definitions  the tables, views, macros, indexes and triggers of an index, for random options
  search       every kind of search over random documents, also with wrong arguments
  exchange     an index made by one engine, searched and changed in turns by both

Each case is a script of SQL that both engines run. Their output and errors must be equal. Usage:
  python3 scripts/fts-compatibility.py --oracle duckdb --extensions DIR --roastedduck CLI --out DIR
"""
import argparse
import json
from pathlib import Path
import random
import subprocess

STEMS = ['quack', 'bark', 'swim', 'run', 'data', 'base', 'catalog', 'connect', 'duck', 'fox', 'the', 'and', 'of', 'be',
         'naïve', 'café', 'Straße', 'über', 'привет', '東京', 'กขค', '2024', '3.14', "o'neil", 'x', '🦆', 'e-mail']
ENDINGS = ['', '', '', 'ing', 's', 'ed', 'er', 'ion', 'ions', '!', ',', '.', '_', '-', '?', '*', '\u0301']
SCHEMA = "schema_name LIKE 'fts\\_%' ESCAPE '\\'"
CATALOG = f"""
SELECT table_name, column_name, data_type, is_nullable FROM duckdb_columns() WHERE {SCHEMA} ORDER BY ALL;
SELECT table_name, sql FROM duckdb_tables() WHERE {SCHEMA} ORDER BY ALL;
SELECT view_name, sql FROM duckdb_views() WHERE {SCHEMA} ORDER BY ALL;
SELECT index_name, table_name, sql FROM duckdb_indexes() WHERE {SCHEMA} ORDER BY ALL;
SELECT function_name, function_type, parameters, parameter_types, macro_definition FROM duckdb_functions()
    WHERE {SCHEMA} ORDER BY ALL;
SELECT * EXCLUDE (database_name, database_oid, schema_oid, trigger_oid) FROM duckdb_triggers() ORDER BY trigger_name;
"""


def quote(value):
    return "'" + str(value).replace("'", "''") + "'"


def boolean(value):
    return 'true' if value else 'false'


def text(chooser, longest):
    return ' '.join(chooser.choice(STEMS) + chooser.choice(ENDINGS) for _ in range(chooser.randint(0, longest)))


def documents(chooser, first, count):
    rows = []
    for number in range(first, first + count):
        title = 'NULL' if chooser.random() < 0.1 else quote(text(chooser, 4))
        rows.append(f"({number}, {title}, {quote(text(chooser, 14))})")
    return 'INSERT INTO documents VALUES ' + ', '.join(rows) + ';'


def options(chooser, **fixed):
    chosen = {}
    if chooser.random() < 0.5:
        chosen['stemmer'] = quote(chooser.choice(['none', 'english', 'german', 'porter', 'russian']))
    if chooser.random() < 0.4:
        chosen['stopwords'] = quote(chooser.choice(['none', 'english', 'words']))
    if chooser.random() < 0.3:
        chosen['tokenizer'] = "'opensearch_standard'"
    elif chooser.random() < 0.3:
        chosen['ignore'] = quote(chooser.choice(['[^a-z]+', "[0-9!']+", '']))
    if 'tokenizer' not in chosen and chooser.random() < 0.3:
        chosen['strip_accents'] = boolean(chooser.random() < 0.5)
    for name in ['lower', 'incremental', 'cluster_terms', 'layered_search']:
        if chooser.random() < 0.5:
            chosen[name] = boolean(chooser.random() < 0.7)
    chosen.update(fixed)
    return ''.join(f', {name} = {value}' for name, value in chosen.items())


def setup(chooser, index_options, count=60):
    return f"""CREATE TABLE documents(id INTEGER PRIMARY KEY, title VARCHAR, body VARCHAR);
CREATE TABLE words(sw VARCHAR); INSERT INTO words VALUES ('duck'), ('swim'), ('2024'), ('duck');
{documents(chooser, 0, count)}
PRAGMA create_fts_index('documents', 'id', 'title', 'body'{index_options});
"""


def scoring(chooser, scale=1.0):
    chosen = []
    if chooser.random() < 0.3 * scale:
        chosen.append(f"field_weights := MAP {{'{chooser.choice(['title', 'body'] * 5 + ['oops'])}': "
                      f"{chooser.choice(['2.0', '0.0', '0.5', '3.0', '-1.0'])}}}")
    if chooser.random() < 0.3 * scale:
        chosen.append(f"field_b := MAP {{'{chooser.choice(['title', 'body'])}': {chooser.choice(['0.2', '1.0', '1.5'])}}}")
    if chooser.random() < 0.3 * scale:
        chosen.append(f"scoring_model := '{chooser.choice(['bm25f'] * 3 + ['best_fields'] * 6 + ['wrong'])}'")
    if chooser.random() < 0.2 * scale:
        chosen.append(f"tie_breaker := {chooser.choice(['0.3', '0.0', '0.0', '2.0'])}")
    if chooser.random() < 0.2 * scale:
        chosen.append(f"k := {chooser.choice(['0.5', '2'])}")
    if chooser.random() < 0.2 * scale:
        chosen.append(f"b := {chooser.choice(['0.1', '0.9', '0'])}")
    return chosen


def fields(chooser):
    return [f"fields := '{chooser.choice(['title', 'body', 'title,body', 'body, title', 'title', 'body', 'nothing'])}'"] \
        if chooser.random() < 0.3 else []


def pattern(chooser, mode):
    word = chooser.choice(STEMS[:12]).lower()
    if mode == 'wildcard':
        return chooser.choice([word[:3] + '*', '*' + word[1:4] + '*', word[:2] + '?' + word[3:], '\\*' + word, '*', word])
    return chooser.choice([word[:3] + '.*', '.*' + word[1:4] + '.*', word[:2] + '[a-z]+', word + 's?', '(' + word + ')',
                           word[:2] + '.{0,4}', '^' + word, word + '|x', '.', '[', word])


MODES = ['standard', 'standard', 'autocomplete', 'phrase', 'near', 'autocomplete', 'phrase', 'phrase_prefix', 'near', 'wildcard', 'regex', 'unknown']


def layered_arguments(chooser):
    mode = chooser.choice(MODES)
    query = pattern(chooser, mode) if mode in ('wildcard', 'regex') else text(chooser, 3)
    arguments = fields(chooser) + scoring(chooser)
    if mode != 'standard':
        arguments.append(f"query_mode := '{mode}'")
    if mode == 'near' or chooser.random() < 0.05:
        arguments.append(f'near_distance := {chooser.choice([0, 1, 3, 10, -1])}')
    for name in ['enable_prefix', 'enable_substring', 'enable_fuzzy', 'enable_short_fuzzy', 'expand_exact_terms']:
        if chooser.random() < 0.15:
            arguments.append(f'{name} := {boolean(chooser.random() < 0.5)}')
    if chooser.random() < 0.3:
        arguments.append(f'max_df_ratio := {chooser.choice([1.0, 0.5])}')
    if chooser.random() < 0.1:
        arguments.append(f'term_limit := {chooser.choice([1, 3])}')
    return [quote(query), *arguments]


def node(chooser, depth):
    if depth == 0 or chooser.random() < 0.4:
        mode = chooser.choice(MODES[:-1])
        leaf = {'query': pattern(chooser, mode) if mode in ('wildcard', 'regex') else text(chooser, 2) or 'duck'}
        if mode != 'standard':
            leaf['query_mode'] = mode
        if mode == 'near':
            leaf['near_distance'] = chooser.choice([0, 2, 10])
        if chooser.random() < 0.3:
            leaf['fields'] = [chooser.choice(['title', 'body'])]
        if chooser.random() < 0.3:
            leaf['boost'] = chooser.choice([2.0, 0.5, 3])
        return leaf
    group = {}
    for key, chance in [('must', 0.5), ('should', 0.6), ('must_not', 0.3)]:
        if chooser.random() < chance:
            group[key] = [node(chooser, depth - 1) for _ in range(chooser.randint(1, 2))]
    if 'should' in group and chooser.random() < 0.3:
        group['minimum_should_match'] = chooser.choice([0, 1, 2])
    if chooser.random() < 0.05:
        group['oops'] = 1
    return group


def searches(chooser, count, layered):
    result = []
    for _ in range(count):
        kind = chooser.choice(['match', 'analyze', 'search', 'search', 'scalar', 'query']) if layered else \
            chooser.choice(['match', 'match', 'match', 'analyze'])
        if kind == 'analyze':
            result.append(f'SELECT * FROM fts_main_documents.analyze_text({quote(text(chooser, 6))}) ORDER BY position;')
            continue
        if kind == 'match':
            arguments = [quote(text(chooser, 4)), *fields(chooser), *scoring(chooser)]
            if chooser.random() < 0.3:
                arguments.append(f'conjunctive := {boolean(chooser.random() < 0.8)}')
        elif kind == 'query':
            arguments = [quote(json.dumps(node(chooser, 2), ensure_ascii=False)) + '::JSON', *scoring(chooser, 0.5)]
        else:
            arguments = layered_arguments(chooser)
        name = {'match': 'match_bm25', 'scalar': 'match_layered_bm25', 'search': 'search_layered_bm25',
                'query': 'search_layered_bm25_query'}[kind]
        if kind in ('search', 'query'):
            # Scores that differ in the last bit rank equal documents in any order.
            limit = chooser.choice([', top_k := 5', ', top_k := NULL', ''])
            columns = 'max(rank), count(*)' if 'NULL' not in limit else 'docname'
            result.append(f"SELECT {columns}, round(score, 10) AS score FROM fts_main_documents.{name}"
                          f"({', '.join(arguments)}{limit}) GROUP BY ALL ORDER BY ALL;")
        else:
            result.append(f"SELECT * FROM (SELECT id, round(fts_main_documents.{name}(id, {', '.join(arguments)}), 10) "
                          'AS score FROM documents) WHERE score IS NOT NULL ORDER BY id;')
    return '\n'.join(result)


def contents(layered, clustered):
    """All rows of an incremental index."""
    tables = ['fields', 'docs', 'dict', 'terms', 'stats', 'stopwords', 'index_metadata']
    if layered:
        tables += ['raw_dict', 'term_stats', 'term_stats_by_len', 'term_grams', 'term_prefixes', 'raw_term_grams']
    elif clustered:
        tables.append('__terms_storage')
    return '\n'.join(f'SELECT {quote(name)}, * FROM fts_main_documents.{name} ORDER BY ALL;' for name in tables)


class Engines:
    def __init__(self, args):
        extensions = quote(args.extensions)
        self.commands = {
            'duckdb': ([args.oracle, '-unsigned'], f'SET extension_directories=[{extensions}]; LOAD fts;'),
            'roastedduck': ([args.roastedduck], 'LOAD json; LOAD fts;'),
        }
        self.out = args.out
        self.failures = 0

    def run(self, engine, sql, database=':memory:'):
        command, load = self.commands[engine]
        limits = "SET memory_limit='2GB'; SET threads=4;"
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


def exchange(engines, chooser, name, creator, other):
    layered = chooser.random() < 0.6
    clustered = chooser.random() < 0.5
    index_options = options(chooser, incremental='true', layered_search=boolean(layered), cluster_terms=boolean(clustered))
    database = engines.out / f'{name}.db'
    engines.run(creator, f"ATTACH {quote(database)} AS made (STORAGE_VERSION 'v2.0.0'); USE made;\n"
                + setup(chooser, index_options))
    next_id = 60
    for turn, engine in enumerate([other, creator, other]):
        deleted = f'id % 7 = {turn}' if chooser.random() < 0.7 else f'id < {turn * 5}'
        change = f'DELETE FROM documents WHERE {deleted};\n{documents(chooser, next_id, 12)}'
        next_id += 12
        # The same change by both engines, on copies of the file.
        copies = {}
        for writer in engines.commands:
            copies[writer] = engines.out / f'{name}-{turn}-{writer}.db'
            copies[writer].write_bytes(database.read_bytes())
            engines.run(writer, change, copies[writer])
        read = contents(layered, clustered) + CATALOG + searches(chooser, 6, layered)
        results = [engines.run(reader, read, copies[writer]) for reader in engines.commands for writer in engines.commands]
        for number, result in enumerate(results[1:]):
            engines.compare(f'{name}-{turn}-{number}', change + read, (results[0], result))
        database.write_bytes(copies[engine].read_bytes())
        for copy in copies.values():
            copy.unlink()
    # What `other` leaves after it drops the index, `creator` must see too.
    left = f'{CATALOG}SELECT count(*) FROM documents;'
    dropped = engines.run(other, f"PRAGMA drop_fts_index('documents');\n{left}", database)
    engines.compare(name + '-drop', left, (dropped, engines.run(creator, left, database)))
    database.unlink()


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    for name in ['oracle', 'extensions', 'roastedduck', 'out']:
        parser.add_argument('--' + name, type=Path, required=True)
    parser.add_argument('--cases', type=int, default=20, help='of each kind')
    parser.add_argument('--seed', type=int, default=1)
    parser.add_argument('--kinds', default='definitions,search,exchange')
    args = parser.parse_args()
    args.out.mkdir(parents=True)
    engines = Engines(args)
    for kind in args.kinds.split(','):
        errors = 0
        for case in range(args.seed, args.seed + args.cases):
            chooser = random.Random(f'{kind}{case}')
            name = f'{kind}-{case}'
            if kind == 'definitions':
                engines.both(name, setup(chooser, options(chooser), 5) + CATALOG)
            elif kind == 'search':
                layered = chooser.random() < 0.8
                index_options = options(chooser, layered_search=boolean(layered))
                sql = setup(chooser, index_options) + searches(chooser, 40, layered)
                errors += engines.both(name, sql)[2].count('Error')
            else:
                exchange(engines, chooser, name, *chooser.sample(list(engines.commands), 2))
        print(f'{kind}: {args.cases} cases' + (f', {errors} of the searches fail in DuckDB' if errors else ''))
    print(f'{engines.failures} differences')
    raise SystemExit(engines.failures != 0)


if __name__ == '__main__':
    main()
