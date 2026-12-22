#!/usr/bin/env python3
"""Run the check scripts of the pinned Azure extension (`test/*/check_*.py`) on both engines.

They count token requests and compare the spelling of ADLS glob results against local mocks.
roastedDuck contains the extension, so its copies of the scripts load it by name.
"""
import argparse
import os
from pathlib import Path
import subprocess
import sys

CHECKS = ['dfs_mock/check_glob_spelling.py', 'token_requests/check_token_requests.py']


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ['cli', 'oracle', 'source', 'extension', 'out']:
        parser.add_argument('--' + name, type=Path, required=True)
    args = parser.parse_args()
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=False)
    env = {k: v for k, v in os.environ.items() if not k.startswith(('AZURE_', 'AWS_', 'AI_AGENT'))}
    env['TMPDIR'] = str(out)
    failed = False
    for check in CHECKS:
        original = (args.source / 'test' / check).read_text()
        for engine, cli in [('cpp', args.oracle), ('rust', args.cli)]:
            script = out / engine / Path(check).name
            script.parent.mkdir(exist_ok=True)
            text = original
            if engine == 'rust':
                assert "LOAD '{extension}'" in text
                text = text.replace("LOAD '{extension}'", 'LOAD azure')
            script.write_text(text)
            run = subprocess.run([sys.executable, str(script), str(cli.resolve()), str(args.extension.resolve())],
                                 text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, env=env, timeout=180)
            script.with_suffix('.log').write_text(run.stdout)
            print(engine, check, 'pass' if run.returncode == 0 else 'FAIL')
            failed |= run.returncode != 0
    raise SystemExit(failed)


if __name__ == '__main__':
    main()
