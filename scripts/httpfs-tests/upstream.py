#!/usr/bin/env python3
"""Run the SQL tests of duckdb-httpfs, unchanged, on both engines against an owned SeaweedFS.

The servers and variables are those of upstream's CI (`scripts/run_s3_test_server.sh`,
`set_s3_test_server_variables.sh`, `run_squid.sh`). A transport adapter sends the test hosts to
loopback inside the test processes only, and lets them reach just the public hosts named here."""
import argparse
from collections import Counter
from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import shutil
import subprocess

from http_fixture import ForwardProxy, HttpServer
from seaweedfs_fixture import HOST, USER, SeaweedFs

ROOT = Path(__file__).resolve().parents[2]
PUBLIC_HOSTS = ['github.com', 'raw.githubusercontent.com', 'objects.githubusercontent.com',
                'release-assets.githubusercontent.com', 'blobs.duckdb.org', 'duckdb.org', 'huggingface.co',
                'cdn-lfs.huggingface.co', 'cdn-lfs.hf.co', 'cas-bridge.xethub.hf.co', 'us.aws.cdn.hf.co',
                'us.gcp.cdn.hf.co', 'cas-server.xethub.hf.co', 'datasets-server.huggingface.co',
                'd37ci6vzurychx.cloudfront.net', 'coiled-datasets.s3.us-east-2.amazonaws.com', 'api.spring.io',
                'coiled-datasets.s3.amazonaws.com', 'coiled-datasets.s3.us-east-1.amazonaws.com',
                'coiled-datasets.s3.eu-west-1.amazonaws.com', 'storage.googleapis.com', 'pudl.catalyst.coop.s3.amazonaws.com',
                's3.amazonaws.com', 's3.us-west-2.amazonaws.com', 's3.us-east-2.amazonaws.com', 's3.eu-west-1.amazonaws.com',
                'pudl.catalyst.coop.s3.us-west-2.amazonaws.com', 'overturemaps-us-west-2.s3.us-west-2.amazonaws.com',
                'overturemaps-us-west-2.s3.eu-west-1.amazonaws.com', 'overturemaps-us-west-2.s3.amazonaws.com',
                'extensions.duckdb.org', 'duckdb-public-gzip-test.s3.us-east-2.amazonaws.com']


def seeds(oracle, core, out):
    """The files of `scripts/generate_presigned_url.sh`, made once by the C++ shell."""
    if (out / 'done').exists():
        return out
    out.mkdir(parents=True, exist_ok=True)

    def run(database, statements):
        subprocess.run([oracle, '-no-agent', '-batch', '-bail', '-unsigned', database], input=statements, text=True,
                       check=True, cwd=out, stdout=subprocess.DEVNULL)

    storage = (core / 'test/sql/storage_version/generate_storage_version.sql').read_text()
    run(':memory:', "ATTACH 'attach.db' AS db (STORAGE_VERSION 'latest'); USE db;\n" + storage)
    run('lineitem_sf1.db', "CALL dbgen(sf=1);\nCOPY lineitem TO 'presigned-url-lineitem.parquet' (FORMAT parquet);\n")
    (out / 'done').touch()
    return out


def tree(source, core, out):
    """The directory the tests run in: upstream's checkout with DuckDB as its submodule."""
    shutil.copytree(source / 'data', out / 'data')
    shutil.copytree(source / 'test', out / 'test')
    shutil.copyfile(source / 'README.md', out / 'README.md')
    (out / 'duckdb').symlink_to(core, target_is_directory=True)
    for test in (out / 'test').rglob('*.test*'):
        for relative in re.findall(r"'(data/[^'*?\[\]{}]+)'", test.read_text()):
            if not (out / relative).exists() and (core / relative).is_file():
                (out / relative).parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(core / relative, out / relative)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ['slt', 'shim', 'source', 'core', 'extensions', 'weed', 'transport', 'seeds', 'out']:
        parser.add_argument('--' + name, type=Path, required=True)
    parser.add_argument('--engine', choices=['cpp', 'rust', 'both'], default='both')
    parser.add_argument('--jobs', type=int, default=3)
    parser.add_argument('--timeout', type=int, default=120)
    parser.add_argument('paths', nargs='*', default=['test/sql', 'test/extension'])
    args = parser.parse_args()
    out, source, core = args.out.resolve(), args.source.resolve(), args.core.resolve()
    out.mkdir(parents=True, exist_ok=False)
    made = seeds(core / 'build/release/duckdb', core, args.seeds.resolve())
    # DuckDB's repository layout: <version>/<platform>/<name>.duckdb_extension.
    repository = args.extensions.resolve().parents[1]
    report = {}
    for engine in ['cpp', 'rust'] if args.engine == 'both' else [args.engine]:
        directory = out / engine
        root = directory / 'root'
        root.mkdir(parents=True)
        tree(source, core, root)
        for name in ['secrets', 'extensions', 'home', 'tmp']:
            (directory / name).mkdir()
        with ExitStack() as stack:
            config = source / 'scripts/seaweedfs_s3_config.json'
            server = stack.enter_context(SeaweedFs(args.weed, config, directory / 'seaweedfs'))
            http = stack.enter_context(HttpServer(directory / 'http'))
            origins = {HOST: server.port}
            open_proxy = stack.enter_context(ForwardProxy(directory / 'proxy-public', origins))
            closed_proxy = stack.enter_context(ForwardProxy(directory / 'proxy-private', origins, ('john', 'doe')))
            env = {key: value for key, value in os.environ.items()
                   if not key.startswith(('AWS_', 'DUCKDB_', 'SLT_ORACLE', 'AZURE_', 'HF_', 'HUGGING', 'DYLD_'))
                   and key.lower() not in ['http_proxy', 'https_proxy', 'all_proxy', 'no_proxy']}
            env.update(HOME=str(directory / 'home'), TMPDIR=str(directory / 'tmp'), TZ='UTC',
                       AWS_EC2_METADATA_DISABLED='true', AWS_DEFAULT_REGION='eu-west-1',
                       AWS_ACCESS_KEY_ID=USER[0], AWS_SECRET_ACCESS_KEY=USER[1],
                       DUCKDB_S3_ENDPOINT=f'{HOST}:9000', DUCKDB_S3_USE_SSL='false', S3_TEST_SERVER_AVAILABLE='1',
                       PYTHON_HTTP_SERVER_URL=http.url, PYTHON_HTTP_SERVER_DIR=str(http.directory),
                       LOCAL_EXTENSION_REPO=str(repository),
                       DYLD_INSERT_LIBRARIES=str(args.transport.resolve()),
                       ROASTEDDUCK_FIXTURE_S3_PORT=str(server.port),
                       ROASTEDDUCK_FIXTURE_PUBLIC_HOSTS=','.join(PUBLIC_HOSTS),
                       SLT_ORACLE_EXTENSION_DIRECTORY=str(args.extensions.resolve()),
                       SLT_FIXTURE_SECRET_DIRECTORY=str(directory / 'secrets'),
                       SLT_FIXTURE_EXTENSION_DIRECTORY=str(directory / 'extensions'))
            for local, name, variable in [
                    (core / 'data/csv/phonenumbers.csv', 'phonenumbers.csv', 'S3_SMALL_CSV_PRESIGNED_URL'),
                    (core / 'data/parquet-testing/glob/t1.parquet', 't1.parquet', 'S3_SMALL_PARQUET_PRESIGNED_URL'),
                    (made / 'presigned-url-lineitem.parquet', 'lineitem_large.parquet', 'S3_LARGE_PARQUET_PRESIGNED_URL'),
                    (made / 'attach.db', 'attach.db', 'S3_ATTACH_DB_PRESIGNED_URL'),
                    (made / 'lineitem_sf1.db', 'lineitem_sf1.db', None)]:
                server.client.upload_file(str(local), 'test-bucket', 'presigned/' + name)
                if variable:
                    env[variable] = server.presigned('presigned/' + name)
            env['S3_ATTACH_DB'] = 's3://test-bucket/presigned/attach.db'
            proxied = dict(env, HTTP_PROXY_PUBLIC=open_proxy.address, HTTP_PROXY=open_proxy.address,
                           HTTP_PROXY_PRIVATE=closed_proxy.address, HTTP_PROXY_PRIVATE_USERNAME='john',
                           HTTP_PROXY_PRIVATE_PASSWORD='doe')
            files = []
            for path in args.paths:
                path = root / path
                files += sorted(path.rglob('*.test*')) if path.is_dir() else [path]
            # Upstream sets the variables of the S3 server only for the tests that need it.
            plain = {key: value for key, value in env.items()
                     if not key.startswith(('S3_', 'DUCKDB_S3_')) and key not in
                     ('AWS_DEFAULT_REGION', 'AWS_ACCESS_KEY_ID', 'AWS_SECRET_ACCESS_KEY')}
            needs_server = [file for file in files if 'require-env S3_TEST_SERVER_AVAILABLE' in file.read_text()]
            behind_proxy = [file for file in files if 'require-env HTTP_PROXY_PUBLIC' in file.read_text()]
            groups = {'plain': ([file for file in files if file not in needs_server], plain),
                      'server': ([file for file in needs_server if file not in behind_proxy], env),
                      'proxy': ([file for file in behind_proxy if file in needs_server], proxied)}
            rows = []
            for group, (members, environment) in groups.items():
                if not members:
                    continue
                listed = directory / f'{group}.txt'
                listed.write_text(''.join(f'{file.relative_to(root)}\n' for file in members))
                results = directory / f'{group}.jsonl'
                command = [args.slt.resolve(), 'run', '--engine', engine, '--root', root, '--jobs', args.jobs,
                           '--timeout-secs', args.timeout, '--require', 'httpfs', '--out', results,
                           '--log-dir', directory / 'logs', '--files-from', listed]
                if engine == 'cpp':
                    command += ['--shim', args.shim.resolve()]
                with (directory / f'{group}.log').open('w') as log:
                    subprocess.run(list(map(str, command)), env=environment, stdout=log, stderr=subprocess.STDOUT)
                rows += [json.loads(line) for line in results.read_text().splitlines()]
        report[engine] = {row['file']: row for row in rows}
        print(engine, dict(Counter(row['status'] for row in rows)), flush=True)
    (out / 'verification.json').write_text(json.dumps(report, indent=1) + '\n')
    for file in sorted({file for rows in report.values() for file in rows}):
        row = {engine: rows.get(file, {}) for engine, rows in report.items()}
        if any(result.get('status') != 'pass' for result in row.values()):
            print(file)
            for engine, result in row.items():
                failure = result.get('failure') or {}
                text = failure.get('message') or result.get('reason') or ''
                print('   ', engine, result.get('status'), failure.get('line', ''), ' '.join(str(text).split())[:400])


if __name__ == '__main__':
    main()
