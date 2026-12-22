#!/usr/bin/env python3
"""Runs the SQL tests of duckdb-aws, unchanged, in both engines.

The servers, the credential files and the variables are those of DuckDB's workflow
(`.github/workflows/MinioTests.yml`), on this machine. A transport adapter leads the names of the
test hosts to them, and a sandbox keeps everything else out of reach (macOS). Tests that want a
real account are skipped, as they are there."""
import argparse
from collections import Counter
from contextlib import ExitStack
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / 'scripts/httpfs-tests'))
from http_fixture import ForwardProxy  # noqa: E402
from seaweedfs_fixture import HOST, SeaweedFs, free_port  # noqa: E402

SANDBOX = ['/usr/bin/sandbox-exec', '-p', '(version 1)(allow default)(deny network-outbound)'
           '(allow network-outbound (remote ip "localhost:*"))'
           '(allow network-outbound (remote unix-socket))']
# Fails in both engines: it has the words of the HTTP client that httpfs used before 2.0.
OUTDATED = ['test/sql/aws_secret_aws.test']
ENVIRONMENT_TESTS = ['aws_secret_chains_env', 'aws_secret_refresh']


def made_files(script, home):
    """`~/.aws` as the script of the extension writes it."""
    subprocess.run(['bash', script], env={'HOME': str(home), 'PATH': os.environ['PATH']}, check=True)
    return dict(AWS_CONFIG_FILE=str(home / '.aws/config'),
                AWS_SHARED_CREDENTIALS_FILE=str(home / '.aws/credentials'))


def enter_sandbox():
    """Starts this script again in the sandbox, which its children then share. A sandboxed command
    of its own would lose the transport adapter: the system takes it from its own programs."""
    if 'AWS_TESTS_SANDBOX' not in os.environ:
        os.environ['AWS_TESTS_SANDBOX'] = '1'
        os.execv(SANDBOX[0], [*SANDBOX, sys.executable, '-B', *sys.argv])


def run(arguments, engine, group, files, environment, directory):
    listed, results = directory / f'{group}.txt', directory / f'{group}.jsonl'
    listed.write_text(''.join(f'{file}\n' for file in files))
    command = [arguments.slt.resolve(), 'run', '--engine', engine, '--root', directory / 'root',
               '--jobs', arguments.jobs, '--timeout-secs', 120, '--require', 'aws', '--require', 'httpfs',
               '--out', results, '--log-dir', directory / 'logs', '--files-from', listed]
    if engine == 'cpp':
        command += ['--shim', arguments.shim.resolve()]
    with (directory / f'{group}.log').open('w') as log:
        subprocess.run(list(map(str, command)), env=environment, stdout=log, stderr=subprocess.STDOUT)
    return [json.loads(line) for line in results.read_text().splitlines()]


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    for name, text in [('slt', 'the test runner'), ('shim', "the runner's library for DuckDB"),
                       ('source', 'a checkout of duckdb-aws'), ('core', 'a checkout of DuckDB'),
                       ('extensions', "directory with DuckDB's extension files"),
                       ('weed', "SeaweedFS's program"), ('transport', 'oracle_transport.c, built'),
                       ('out', 'a new directory for the results')]:
        parser.add_argument('--' + name, type=Path, required=True, help=text)
    parser.add_argument('--engine', choices=['cpp', 'rust', 'both'], default='both')
    parser.add_argument('--jobs', type=int, default=3)
    arguments = parser.parse_args()
    enter_sandbox()
    out, source = arguments.out.resolve(), arguments.source.resolve()
    out.mkdir(parents=True, exist_ok=False)
    report = {}
    for engine in ['cpp', 'rust'] if arguments.engine == 'both' else [arguments.engine]:
        directory = out / engine
        root = directory / 'root'
        shutil.copytree(source / 'test', root / 'test')
        (root / 'duckdb').symlink_to(arguments.core.resolve(), target_is_directory=True)
        for name in ['secrets', 'extensions', 'home', 'tmp']:
            (directory / name).mkdir()
        credentials = made_files(source / 'scripts/create_minio_credential_file.sh', directory / 'home')
        token, port = 'duckdb-container-test-token', free_port()
        with ExitStack() as stack:
            server = stack.enter_context(
                SeaweedFs(arguments.weed, source / 'scripts/seaweedfs_s3_config.json', directory / 'seaweedfs'))
            origins = {HOST: server.port}
            proxy = stack.enter_context(ForwardProxy(directory / 'proxy', origins))
            login_proxy = stack.enter_context(
                ForwardProxy(directory / 'login-proxy', origins, ('admin', 'password')))
            container = stack.enter_context(subprocess.Popen(
                [sys.executable, '-I', source / 'scripts/run_container_credentials_test_server.py', str(port), token],
                stdout=subprocess.DEVNULL))
            stack.callback(container.terminate)
            plain = {key: value for key, value in os.environ.items()
                     if not key.startswith(('AWS_', 'DUCKDB_', 'SLT_ORACLE', 'S3_', 'RDS_', 'PG', 'DYLD_'))
                     and key.lower() not in ['http_proxy', 'https_proxy', 'all_proxy', 'no_proxy']}
            plain.update(HOME=str(directory / 'home'), TMPDIR=str(directory / 'tmp'), AWS_EC2_METADATA_DISABLED='true',
                         S3_TEST_SERVER_AVAILABLE='1', DUCKDB_S3_ENDPOINT=f'{HOST}:9000', DUCKDB_S3_USE_SSL='false',
                         DYLD_INSERT_LIBRARIES=str(arguments.transport.resolve()),
                         ROASTEDDUCK_FIXTURE_S3_PORT=str(server.port),
                         # Nothing listens here: the roles of the tests are nowhere to be had.
                         ROASTEDDUCK_FIXTURE_TLS_PORT='1',
                         SLT_ORACLE_EXTENSION_DIRECTORY=str(arguments.extensions.resolve()),
                         SLT_FIXTURE_SECRET_DIRECTORY=str(directory / 'secrets'),
                         SLT_FIXTURE_EXTENSION_DIRECTORY=str(directory / 'extensions'))
            base = plain | credentials
            testing = base | {'DUCKDB_AWS_TESTING_ENV_AVAILABLE': '1'}
            groups = {
                'environment': testing | {'AWS_ACCESS_KEY_ID': 'duckdb_env_testing_id',
                                          'AWS_SECRET_ACCESS_KEY': 'duckdb_env_testing_key',
                                          'AWS_DEFAULT_REGION': 'duckdb_env_testing_region'},
                'profile': testing | {'AWS_PROFILE': 'minio-testing-2'},
                'container': plain | {'AWS_CONTAINER_CREDENTIALS_FULL_URI': f'http://127.0.0.1:{port}/creds',
                                      'AWS_CONTAINER_AUTHORIZATION_TOKEN': token},
                'proxy': base | {'HTTP_PROXY_PUBLIC': proxy.address},
                'proxy with a login': base | {'HTTP_PROXY_PUBLIC': login_proxy.address},
            }
            of_group = {'aws_secret_sso_profile_env': 'profile', 'aws_secret_container_env': 'container',
                        'aws_secret_http_proxy': 'proxy', 'aws_secret_http_proxy_with_auth': 'proxy with a login',
                        **dict.fromkeys(ENVIRONMENT_TESTS, 'environment')}
            members = {'all others': []} | {group: [] for group in groups}
            for file in sorted((root / 'test').rglob('*.test*')):
                members[of_group.get(file.name.split('.')[0], 'all others')].append(file.relative_to(root))
            rows = []
            logs = {'proxy': proxy, 'proxy with a login': login_proxy}
            for group, files in members.items():
                if group in logs:
                    # The tests look for their requests in the log of the proxy.
                    log = root / 'mitmproxy.log'
                    log.unlink(missing_ok=True)
                    log.symlink_to(logs[group].out / 'requests.jsonl')
                rows += run(arguments, engine, group, files, groups.get(group, base), directory)
        report[engine] = {row['file']: row for row in rows}
        print(engine, dict(Counter(row['status'] for row in rows)), flush=True)
    (out / 'verification.json').write_text(json.dumps(report, indent=1) + '\n')
    for file in sorted({file for rows in report.values() for file in rows}):
        results = {engine: rows.get(file, {}) for engine, rows in report.items()}
        if all(result.get('status') == 'pass' for result in results.values()):
            continue
        print(file)
        for engine, result in results.items():
            failure = result.get('failure') or {}
            text = failure.get('message') or result.get('reason') or ''
            print('   ', engine, result.get('status'), failure.get('line', ''), ' '.join(str(text).split())[:300])
    return any(result['status'] not in ('pass', 'skip') and file not in OUTDATED
               for rows in report.values() for file, result in rows.items())


if __name__ == '__main__':
    sys.exit(main())
