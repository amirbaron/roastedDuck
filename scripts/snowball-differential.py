#!/usr/bin/env python3
"""Compare stem() of roastedDuck with DuckDB 2.0.1 and its official fts extension, for all names.

The words of an algorithm are made of the strings in its own tables, so that they reach its rules,
with random letters around them. Usage:
  python3 scripts/snowball-differential.py --oracle duckdb --extensions DIR --roastedduck CLI --out DIR
"""
import argparse
import json
from pathlib import Path
import random
import re
import subprocess

ROOT = Path(__file__).resolve().parent.parent
AMONG = re.compile(r'Among\("((?:[^"\\]|\\.)*)"')
BOUNDARIES = ['', ' ', 'information information', 'information ', 'INFORMATION', 'Connection', '🦆', 'a\nword',
              'word\tword', 'café', 'cafe\u0301', 'привет', 'العربية', 'தமிழ்', 'हिन्दी', 'šuma', '\u200b', '\r\n',
              "can't", "'s", "''", 'i' * 4096 + 'nformation']


def unescape(text):
    text = re.sub(r'\\u\{([0-9a-fA-F]+)\}', lambda match: chr(int(match[1], 16)), text)
    return text.replace("\\'", "'").replace('\\"', '"').replace('\\\\', '\\')


def words(algorithm, count, dictionary):
    source = (ROOT / f'crates/snowball/src/algorithms/{algorithm}_stemmer.rs').read_text()
    parts = [unescape(part) for part in AMONG.findall(source) if part]
    letters = sorted({letter for part in parts for letter in part} | set('aeiou'))
    chooser = random.Random(algorithm)
    result = list(BOUNDARIES) + parts
    for word in dictionary:
        result.append(word + chooser.choice(parts) if chooser.random() < 0.3 else word)
    while len(result) < count:
        word = ''.join(chooser.choice(letters) for _ in range(chooser.randint(0, 8)))
        for _ in range(chooser.randint(0, 3)):
            word += chooser.choice(parts)
            if chooser.random() < 0.2:
                word += chooser.choice(letters)
        result.append(word.upper() if chooser.random() < 0.02 else word)
    return result


def quote(value):
    return "'" + str(value).replace("'", "''") + "'"


def stem(command, setup, names, inputs, output):
    selects = [f'''COPY (SELECT id, to_hex(encode(stem(decode(from_hex(word)), {quote(name)}))) AS stem
        FROM read_csv({quote(path)}, columns={{'id': 'BIGINT', 'word': 'VARCHAR'}}, header=false, nullstr='NULL')
        ORDER BY id) TO {quote(f'{output}-{name}.csv')} (HEADER false);''' for name, path in names_with_inputs(names, inputs)]
    subprocess.run([*command, '-c', setup + 'SET memory_limit=\'2GB\'; SET threads=4;' + '\n'.join(selects)], check=True)


def names_with_inputs(names, inputs):
    return [(name, inputs[algorithm]) for name, algorithm in names]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ['oracle', 'extensions', 'roastedduck', 'out']:
        parser.add_argument('--' + name, type=Path, required=True)
    parser.add_argument('--words', type=int, default=100_000, help='per algorithm')
    args = parser.parse_args()
    args.out.mkdir(parents=True)
    provenance = json.loads((ROOT / 'crates/snowball/provenance.json').read_text())
    algorithms = [row['name'] for row in provenance['algorithms']]
    names = [(name, name) for name in algorithms]
    names += [(alias, name) for alias, name in provenance['aliases'] if alias != name] + [('none', 'english')]
    dictionary = Path('/usr/share/dict/words')
    dictionary = dictionary.read_text().split()[::10] if dictionary.exists() else []
    inputs = {}
    for name in algorithms:
        inputs[name] = args.out / f'{name}.words.csv'
        inputs[name].write_text(''.join(
            f'{number},{word.encode().hex()}\n' for number, word in enumerate(words(name, args.words, dictionary))))
    setup = f"SET extension_directories=[{quote(args.extensions)}]; LOAD fts;"
    stem([args.oracle, '-no-agent', '-unsigned'], setup, names, inputs, args.out / 'duckdb')
    stem([args.roastedduck], 'LOAD fts;', names, inputs, args.out / 'roastedduck')
    total = different = 0
    for name, _ in names:
        expected = (args.out / f'duckdb-{name}.csv').read_bytes().splitlines()
        actual = (args.out / f'roastedduck-{name}.csv').read_bytes().splitlines()
        assert len(expected) == len(actual) >= args.words, name
        total += len(expected)
        mismatches = [pair for pair in zip(expected, actual) if pair[0] != pair[1]]
        different += len(mismatches)
        if mismatches:
            print(f'{name}: {len(mismatches)} differences, first {mismatches[0]}')
    print(f'{len(names)} names, {total} words, {different} differences')
    raise SystemExit(different != 0)


if __name__ == '__main__':
    main()
