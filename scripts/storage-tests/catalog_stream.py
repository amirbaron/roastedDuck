"""Compare the checkpointed catalogs of two DuckDB database files entry by entry.

Usage: catalog_stream.py ENTRIES_TOOL VERSION A.db B.db

ENTRIES_TOOL is the `catalog_stream_entries` example of roastedduck-catalog. The catalog
metadata stream of each file is extracted (following the metadata block chain from the
active database header), split into entries by the tool, and the entries are paired in
order. Prints one line per entry: identical, or the first differing byte with the
`CreateInfo` JSON of both sides. Exit status 0 when the streams are identical.
"""
import json
import struct
import subprocess
import sys
import tempfile

HEADER = 4096
INVALID = 0xFFFFFFFFFFFFFFFF


def catalog_stream(path):
    """The bytes of the catalog metadata chain of the database file at `path`."""
    data = open(path, 'rb').read()
    headers = []
    for offset in (HEADER, 2 * HEADER):
        iteration, meta_block, _free_list, _block_count, block_alloc_size = struct.unpack_from(
            '<QQQQQ', data, offset + 8)
        headers.append((iteration, meta_block, block_alloc_size))
    _, pointer, block_size = max(headers)
    sub_block = ((block_size - 8) // 64) // 8 * 8
    out = bytearray()
    while pointer != INVALID:
        block_id, index = pointer & ((1 << 56) - 1), pointer >> 56
        start = 3 * HEADER + block_id * block_size + 8 + index * sub_block
        pointer, = struct.unpack_from('<Q', data, start)
        out += data[start + 8:start + sub_block]
    return bytes(out)


def entries(tool, version, stream):
    with tempfile.NamedTemporaryFile(suffix='.bin') as file:
        file.write(stream)
        file.flush()
        result = subprocess.run([tool, file.name, version], capture_output=True, text=True)
    if result.returncode != 0:
        raise SystemExit(f'{tool} failed: {result.stderr.strip()}')
    return [json.loads(line) for line in result.stdout.splitlines() if line.strip()]


def first_difference(a, b):
    for index, (x, y) in enumerate(zip(a, b)):
        if x != y:
            return index
    return None if len(a) == len(b) else min(len(a), len(b))


def main():
    if len(sys.argv) != 5:
        raise SystemExit(__doc__)
    tool, version, a_path, b_path = sys.argv[1:]
    a_stream, b_stream = catalog_stream(a_path), catalog_stream(b_path)
    a_entries, b_entries = entries(tool, version, a_stream), entries(tool, version, b_stream)
    a_used = a_entries[-1]['end'] if a_entries else 0
    b_used = b_entries[-1]['end'] if b_entries else 0
    identical = a_stream[:a_used + 4] == b_stream[:b_used + 4]
    print(f'catalog streams: {a_used} and {b_used} bytes of entries; identical: {identical}')
    for index in range(max(len(a_entries), len(b_entries))):
        a = a_entries[index] if index < len(a_entries) else None
        b = b_entries[index] if index < len(b_entries) else None
        if a is None or b is None:
            print(f'entry {index}: only in {"B" if a is None else "A"}: {(a or b)["info"]}')
            continue
        if a['bytes'] == b['bytes']:
            print(f'entry {index} ({a["type"]}): identical')
            continue
        diff = first_difference(bytes.fromhex(a['bytes']), bytes.fromhex(b['bytes']))
        info_part = 'create info' if diff < a['info_end'] - a['start'] else 'storage pointers'
        print(f'entry {index} ({a["type"]}): differs at byte {diff} ({info_part})')
        if a['info'] != b['info']:
            print(f'  A {a["info"]}')
            print(f'  B {b["info"]}')
        else:
            print('  same CreateInfo JSON')
    return 0 if identical else 1


if __name__ == '__main__':
    sys.exit(main())
