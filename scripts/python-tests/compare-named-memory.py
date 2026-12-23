"""Public Python named-memory lifetime, sharing and path-independence controls."""
import gc, json, os, sys
from pathlib import Path
import duckdb

report_path = Path(sys.argv[1]).resolve()
root = Path('named-memory').resolve()
root.mkdir()
os.chdir(root)
outcomes = {}

def count(con):
    return con.execute("SELECT count(*) FROM information_schema.tables WHERE table_name='marker'").fetchone()[0]

def close(*connections):
    for c in connections:
        c.close()
    gc.collect()
a = duckdb.connect(':memory:exact')
a.execute('CREATE TABLE marker AS SELECT 42 AS value')
b = duckdb.connect(':memory:exact')
outcomes['live-same-name'] = {'rows': b.execute('SELECT value FROM marker').fetchall()}
outcomes['introspection'] = {'database': b.execute('SELECT current_database()').fetchone()[0], 'databases': b.execute('SELECT path FROM duckdb_databases() WHERE NOT internal').fetchall()}
close(a, b)
del a, b
gc.collect()
c = duckdb.connect(':memory:exact')
outcomes['last-close-drops-data'] = {'count': count(c)}
close(c)
del c
a = duckdb.connect(':memory:cwd')
a.execute('CREATE TABLE marker AS SELECT 42 AS value')
other = root / 'other'
other.mkdir()
os.chdir(other)
b = duckdb.connect(':memory:cwd')
outcomes['cwd-independent'] = {'count': count(b)}
close(a, b)
del a, b
os.chdir(root)
a = duckdb.connect(':memory:Upper')
a.execute('CREATE TABLE marker AS SELECT 42 AS value')
b = duckdb.connect(':memory:upper')
outcomes['case-contract'] = {'count': count(b)}
close(a, b)
del a, b
a = duckdb.connect(':memory:one')
a.execute('CREATE TABLE marker AS SELECT 42 AS value')
b = duckdb.connect(':memory:two')
outcomes['different-names-independent'] = {'count': count(b)}
close(a, b)
del a, b
a = duckdb.connect()
a.execute('CREATE TABLE marker AS SELECT 42 AS value')
b = duckdb.connect()
outcomes['unnamed-independent'] = {'count': count(b)}
close(a, b)
del a, b
a = duckdb.connect(':memory:readonly')
try:
    b = duckdb.connect(':memory:readonly', read_only=True)
    close(b)
    error = None
except Exception as e:
    error = [type(e).__name__, str(e)]
outcomes['configuration-mismatch'] = {'error': error}
close(a)
del a
for label, first, second in [('dot-segment-is-name-data', ':memory:dir/./name', ':memory:dir/name'), ('repeated-separator-is-name-data', ':memory:other//name', ':memory:other/name')]:
    a = duckdb.connect(first)
    a.execute('CREATE TABLE marker AS SELECT 42 AS value')
    b = duckdb.connect(second)
    outcomes[label] = {'count': count(b)}
    close(a, b)
    del a, b
gc.collect()
files = sorted((str(p.relative_to(root)) for p in root.rglob('*') if p.is_file()))
outcomes['no-persistent-files'] = {'files': files}
report_path.write_text(json.dumps({'outcomes': outcomes}, indent=2) + '\n')
