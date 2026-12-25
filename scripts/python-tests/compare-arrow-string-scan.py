"""Record Arrow-backed Pandas string scan, ownership and re-execution contracts."""
import gc, json, sys, weakref
from pathlib import Path
import duckdb, pandas as pd, pyarrow as pa

def strings(v):
    return pd.Series(v, dtype='string[pyarrow]')

def frame():
    return pd.DataFrame({'x': strings(['duck', '雪', None, 'quack'])})

def cases():
    yield ('basic', frame(), None)
    yield ('unicode-nul-long', pd.DataFrame({'x': strings(['a\x00b', '🌍', 'é' * 4096, None, ''])}), None)
    yield ('empty', pd.DataFrame({'x': strings([])}), None)
    yield ('all-null', pd.DataFrame({'x': strings([None, None])}), None)
    f = frame()
    f.index = pd.Index([10, 11, 12, 13], name='named_index')
    yield ('named-index', f, None)
    f = frame()
    f.index = pd.MultiIndex.from_tuples([(1, 'a'), (1, 'b'), (2, 'a'), (2, 'b')], names=['first', 'second'])
    yield ('multi-index', f, None)
    f = pd.concat([strings(['a', None]), strings(['b', 'c']), strings(['d', 'e'])], axis=1)
    f.columns = ['X', 'x', 'x_1']
    yield ('duplicate-names', f, None)
    f = pd.concat([strings(['a']), strings(['b']), strings(['c'])], axis=1)
    f.columns = [1, ('a', 'b'), '雪']
    yield ('nonstring-column-names', f, None)
    arr = pd.arrays.ArrowStringArray(pa.chunked_array([pa.array(['a', None]), pa.array(['雪', ''])]))
    yield ('chunked', pd.DataFrame({'x': pd.Series(arr)}), None)
    yield ('mixed-object', pd.DataFrame({'x': strings(['a', None]), 'y': [{'a': 1}, {'a': 2}]}), None)
    yield ('mixed-integer', pd.DataFrame({'x': strings(['a', None]), 'y': [1, 2]}), None)
    yield ('mixed-python-string', pd.DataFrame({'x': strings(['a', None]), 'y': pd.Series(['b', 'c'], dtype='string[python]')}), None)
    yield ('replace-column', frame(), lambda f: f.__setitem__('x', strings(['NEW'] * 4)))
    yield ('mutate-element', frame(), lambda f: f.loc.__setitem__((0, 'x'), 'NEW'))
    yield ('rename-columns', frame(), lambda f: setattr(f, 'columns', ['renamed']))
    yield ('mutate-null', frame(), lambda f: f.loc.__setitem__((1, 'x'), None))
    yield ('append-row', frame(), lambda f: f.loc.__setitem__((4, 'x'), 'NEW'))
    yield ('owner-drop', frame(), 'drop')
_base_cases = cases

def cases():
    yield from _base_cases()
    values = ['duck', '雪', None, 'a\x00b'] * 1537
    chunks = [pa.array(values[:100]), pa.array(values[100:1948]), pa.array(values[1948:1957]), pa.array(values[1957:])]
    yield ('vector-and-arrow-chunk-boundaries', pd.DataFrame({'x': pd.Series(pd.arrays.ArrowStringArray(pa.chunked_array(chunks)))}), None)
    sliced = pa.array(['prefix'] * 9 + values).slice(13, 4097)
    yield ('nonzero-arrow-offset', pd.DataFrame({'x': pd.Series(pd.arrays.ArrowStringArray(pa.chunked_array([sliced])))}), None)
    nulls = pa.chunked_array([pa.array([None] * 9, type=pa.string()), pa.array([None] * 2050, type=pa.string())])
    yield ('all-null-multichunk', pd.DataFrame({'x': pd.Series(pd.arrays.ArrowStringArray(nulls))}), None)
    chunks = pa.chunked_array([pa.array([], type=pa.string()), pa.array(['a', None, '雪']), pa.array([], type=pa.string())])
    yield ('empty-arrow-chunks', pd.DataFrame({'x': pd.Series(pd.arrays.ArrowStringArray(chunks))}), None)
    yield ('mixed-nullable-integer', pd.DataFrame({'x': strings(['a', None]), 'y': pd.Series([1, None], dtype='Int64')}), None)
outcomes = {}
for name, f, mutate in cases():
    with duckdb.connect(config={'threads': 1}) as con:
        try:
            rel = con.from_df(f)
            if mutate == 'drop':
                ref = weakref.ref(f)
                del f
                gc.collect()
            elif mutate:
                mutate(f)
            before = {'columns': rel.columns, 'types': [str(x) for x in rel.types], 'rows': rel.fetchall()}
            if name in ['mutate-element', 'mutate-null']:
                f.loc[3, 'x'] = 'SECOND'
                before['second_rows'] = rel.fetchall()
            outcomes[name] = before
        except Exception as e:
            outcomes[name] = {'error': type(e).__name__, 'message': str(e)}
Path(sys.argv[1]).write_text(json.dumps({'outcomes': outcomes}, indent=2, ensure_ascii=False) + '\n')
