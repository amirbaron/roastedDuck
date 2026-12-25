#!/usr/bin/env python3
"""Compares which certificates DuckDB and roastedDuck trust for HTTPS.

Both shells read from local servers with a certificate of an authority made for the run, with
different values of `ca_cert_file` and different limits on the file system. They run in a
sandbox that reaches nothing but this machine. Needs macOS and OpenSSL's command line tool.

    python3 scripts/httpfs-tests/certificate_control.py --duckdb <shell> \\
        --duckdb-extensions <directory with the official httpfs> --roastedduck <shell>
"""
import argparse
import difflib
import http.server
import os
from pathlib import Path
import re
import ssl
import subprocess
import sys
import tempfile
import threading
import warnings

SANDBOX = ['/usr/bin/sandbox-exec', '-p',
           '(version 1)(allow default)(deny network-outbound)'
           '(allow network-outbound (remote ip "localhost:*"))'
           '(allow network-outbound (remote unix-socket))']

FILES = ['', 'ca.pem', 'other.pem', 'both.pem', 'half.pem', 'text.pem', 'garbage.pem',
         'empty.pem', 'directory.pem', 'missing.pem']

# Why roastedDuck's output is another one.
DIFFERENCES = {
    'curl empty.pem': 'an empty file does not stop plain HTTP',
}
for file in ['ca.pem', 'both.pem', 'text.pem']:
    DIFFERENCES[f'httplib verified {file}'] = 'DuckDB forgets the file on a redirect to HTTPS'


def openssl(directory, *arguments):
    subprocess.run(['openssl', *arguments], cwd=directory, check=True, capture_output=True)


def make_certificates(directory):
    """`ca.pem`, which signed the server's certificate, and files that are worse."""
    for name in ['ca', 'other']:
        openssl(directory, 'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '2',
                '-keyout', f'{name}.key', '-out', f'{name}.pem', '-subj', f'/CN=fixture {name}',
                '-addext', 'basicConstraints=critical,CA:TRUE')
    openssl(directory, 'req', '-newkey', 'rsa:2048', '-nodes', '-keyout', 'server.key',
            '-out', 'server.csr', '-subj', '/CN=localhost')
    (directory / 'names').write_text('subjectAltName=DNS:localhost,IP:127.0.0.1\n'
                                     'basicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n')
    openssl(directory, 'x509', '-req', '-in', 'server.csr', '-CA', 'ca.pem', '-CAkey', 'ca.key',
            '-CAcreateserial', '-days', '2', '-extfile', 'names', '-out', 'server.pem')
    authority, other = ((directory / name).read_text() for name in ['ca.pem', 'other.pem'])
    broken = '-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n'
    for name, text in [('both', other + authority), ('half', authority + broken),
                       ('text', 'some words\n' + authority), ('garbage', 'garbage\n'), ('empty', '')]:
        (directory / f'{name}.pem').write_text(text)
    (directory / 'directory.pem').mkdir()


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'
    secure_port = None

    def log_message(self, *_):
        pass

    def reply(self, body):
        if self.path == '/redirected':
            self.send_response(302)
            self.send_header('Location', f'https://localhost:{self.secure_port}/file')
            self.send_header('Content-Length', '0')
            self.end_headers()
            return
        self.send_response(200)
        self.send_header('Content-Length', '2')
        self.end_headers()
        if body:
            self.wfile.write(b'ok')

    def do_GET(self):
        self.reply(True)

    def do_HEAD(self):
        self.reply(False)


class Server(http.server.ThreadingHTTPServer):
    def __init__(self, directory=None, version=None):
        super().__init__(('127.0.0.1', 0), Handler)
        if directory:
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            context.load_cert_chain(directory / 'server.pem', directory / 'server.key')
            if version:
                with warnings.catch_warnings():
                    warnings.simplefilter('ignore')
                    context.minimum_version = context.maximum_version = version
                context.set_ciphers('ALL:@SECLEVEL=0')
            self.socket = context.wrap_socket(self.socket, server_side=True,
                                              do_handshake_on_connect=False)
        threading.Thread(target=self.serve_forever, daemon=True).start()

    def handle_error(self, *_):
        pass


def cases(directory, ports):
    def read(scheme, name, port, host='localhost'):
        return f"SELECT content FROM read_text('{scheme}://{host}:{port}/{name}');\n"

    def trust(file):
        return f"SET ca_cert_file='{directory / file}';\n" if file else ''

    secure = read('https', 'file', ports['TLS'])
    plain = read('http', 'file', ports['HTTP'])
    redirected = read('http', 'redirected', ports['HTTP'])
    no_files = "SET disabled_filesystems='LocalFileSystem';\n"
    verified = 'SET enable_server_cert_verification=true;\n'
    for client in ['curl', 'httplib']:
        use = f"SET httpfs_client_implementation='{client}';\n"
        for file in FILES:
            yield f'{client} {file or "no file"}', use + trust(file) + secure + plain + redirected
            if client == 'httplib':
                yield (f'{client} verified {file or "no file"}',
                       use + verified + trust(file) + secure + plain + redirected)
        use += trust('ca.pem')
        yield f'{client} address', use + read('https', 'file', ports['TLS'], '127.0.0.1')
        yield f'{client} TLS 1.1', use + read('https', 'file', ports['TLS11'])
        yield f'{client} TLS 1.2', use + read('https', 'file', ports['TLS12'])
        yield (f'{client} TLS 1.1 unverified',
               use + verified.replace('true', 'false') + read('https', 'file', ports['TLS11']))
        yield f'{client} no TLS', use + read('https', 'file', ports['HTTP'])
        yield f'{client} local files off later', use + secure + no_files + secure
        yield f'{client} local files off', use + no_files + secure + plain + redirected
        yield (f'{client} local files off, no file',
               use + 'RESET ca_cert_file;\n' + no_files + secure + plain + redirected)
        yield (f'{client} other files',
               use + trust('other.pem') + secure + trust('ca.pem') + secure + trust('other.pem') + secure)
        allowed = (f"SET secret_directory='{directory}';\n"
                   f"SET allowed_directories=['https://localhost:{ports['TLS']}/', '{directory}/.duckdb'];\n")
        limited = 'SET enable_external_access=false;\n'
        yield f'{client} file not allowed', use + allowed + limited + secure
        yield (f'{client} file allowed',
               use + allowed + f"SET allowed_paths=['{directory / 'ca.pem'}'];\n" + limited + secure)


def run(shell, setup, sql, directory, ports):
    # Nothing of the user's configuration takes part.
    environment = {'HOME': str(directory), 'PATH': os.environ['PATH']}
    result = subprocess.run([*SANDBOX, shell, '-no-agent', '-list', '-noheader', '-unsigned'],
                            input=setup + 'LOAD httpfs;\nSET http_retries=0;\n' + sql, text=True,
                            capture_output=True, cwd=directory, env=environment, timeout=60)
    text = re.sub(r'\x1b\[[0-9;]*m', '', result.stdout + result.stderr)
    text = re.sub(r'WARNING:\n.*?\n\n', '', text, flags=re.S)
    for name, port in ports.items():
        text = text.replace(f':{port}', f':<{name}>')
    return text.strip()


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    parser.add_argument('--duckdb', required=True)
    parser.add_argument('--duckdb-extensions', required=True)
    parser.add_argument('--roastedduck', required=True)
    parser.add_argument('--case', default='', help='only the cases with this text in their name')
    parser.add_argument('--show', action='store_true', help="print DuckDB's output of every case")
    arguments = parser.parse_args()
    setup = f"SET extension_directories=['{arguments.duckdb_extensions}'];\n"
    same = count = 0
    unexpected = []
    with tempfile.TemporaryDirectory(prefix='certificates-') as temporary:
        directory = Path(temporary).resolve()
        make_certificates(directory)
        with warnings.catch_warnings():
            warnings.simplefilter('ignore')
            old = ssl.TLSVersion.TLSv1_1
        servers = {'TLS': Server(directory), 'TLS11': Server(directory, old),
                   'TLS12': Server(directory, ssl.TLSVersion.TLSv1_2), 'HTTP': Server()}
        ports = {name: server.server_port for name, server in servers.items()}
        Handler.secure_port = ports['TLS']
        for name, sql in cases(directory, ports):
            if arguments.case not in name:
                continue
            count += 1
            expected = run(arguments.duckdb, setup, sql, directory, ports)
            actual = run(arguments.roastedduck, '', sql, directory, ports)
            if arguments.show:
                print(f'== {name}\n{expected}')
            same += expected == actual
            if (expected == actual) == (name in DIFFERENCES):
                unexpected.append(name)
                print(f'== {name}')
                print('\n'.join(difflib.unified_diff(expected.splitlines(), actual.splitlines(),
                                                     'DuckDB', 'roastedDuck', lineterm='', n=0)))
    print(f'{count} cases: {same} the same, {len(unexpected)} not as expected')
    return bool(unexpected)


if __name__ == '__main__':
    sys.exit(main())
