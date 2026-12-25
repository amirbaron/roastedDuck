#!/usr/bin/env python3
"""Compares what DuckDB and roastedDuck ask of AWS, and what they make of the answers.

Each case of `requests.json` runs its statements in both shells. A server on this machine takes the
place of AWS and gives the answers that the case lists; for `ATTACH` another one takes the place of
Postgres. The output of the shells and all requests have to be the same, except in the cases that
DIFFERENCES names.

Both shells run in a sandbox that reaches only this machine (macOS), so no request can get to AWS.
"""

import argparse
import calendar
from concurrent.futures import ThreadPoolExecutor
import difflib
import http.server
import json
import os
from pathlib import Path
import re
import shutil
import socket
import socketserver
import ssl
import struct
import subprocess
import tempfile
import threading
import time

# Why a case differs, as `conformance/divergences.md` explains.
DIFFERENCES = {
    "default credentials/default none": "the warning comes before the names of the columns",
    "credential chain/storage order": "the order of the storages in duckdb_secrets()",
    "credential chain/profile self": "STS is reached at AWS_ENDPOINT_URL",
    "credential chain/config self": "STS is reached at AWS_ENDPOINT_URL",
    "credential chain/sts": "STS is reached at AWS_ENDPOINT_URL",
    "credential chain/sts fail": "STS is reached at AWS_ENDPOINT_URL",
    "credential chain/logs": "the order of the log",
    "CloudFormation/prepared": "each EXECUTE makes the call",
    "CloudFormation/unreachable": "the words of the operating system, not of curl",
    "CloudFormation/via duckdb": "the headers in the log",
    "S3 buckets/no access": "enable_external_access stops all calls",
    "S3 buckets/create names": "a name with a slash or a dot",
    "S3 buckets/meta create": "journal_expiration_days does not wrap around",
    "external resources/types": "the order of SHOW EXTERNAL RESOURCE TYPES",
    "external resources/stack status error": "the spaces in a statement of the extension",
    "external resources/stack resolve arn other": "the spaces in a statement of the extension",
    "external resources/stack status mock none": "an error in place of an internal one",
    "external resources/tb create": "NULL in place of an internal error",
    "external resources/bucket lifecycle": "the words of the operating system, not of curl",
    "attach/redshift port text": "the password is not shown",
}
SANDBOX = ["/usr/bin/sandbox-exec", "-p", "(version 1)(allow default)(deny network-outbound)"
           '(allow network-outbound (remote ip "localhost:*"))'
           '(allow network-outbound (literal "/private/var/run/mDNSResponder"))']
FILES = {
    "config-profiles": """[profile one]
region=r-one
aws_access_key_id=ONE
aws_secret_access_key=x
[profile two]
region=r-two
aws_access_key_id=TWO
aws_secret_access_key=y
[default]
region=r-def
""",
    "config": """[default]
region=r-def
[profile proc]
region=r-proc
credential_process=/bin/echo '{"Version":1,"AccessKeyId":"PK","SecretAccessKey":"PS",\
"SessionToken":"PT","Expiration":"2099-01-01T00:00:00Z"}'
[profile procnoexp]
credential_process=/bin/echo '{"Version":1,"AccessKeyId":"PK","SecretAccessKey":"PS"}'
[profile role]
role_arn=arn:aws:iam::1:role/r
source_profile=base
[profile base]
aws_access_key_id=BASE
aws_secret_access_key=x
[profile self]
role_arn=arn:aws:iam::1:role/r
external_id=ext
aws_access_key_id=SELF
aws_secret_access_key=x
[profile half]
aws_access_key_id=HALF
""",
    "credentials": """[default]
aws_access_key_id=CDEF
aws_secret_access_key=x
[credproc]
credential_process=/bin/echo '{"Version":1,"AccessKeyId":"CPK","SecretAccessKey":"PS"}'
[both]
aws_access_key_id=CBOTH
aws_secret_access_key=x
aws_session_token=tok
""",
}


class Handler(http.server.BaseHTTPRequestHandler):
    """Records a request and sends the first answer whose pattern matches it."""

    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def read_body(self):
        if self.headers.get("transfer-encoding") != "chunked":
            return self.rfile.read(int(self.headers.get("content-length") or 0))
        body = b""
        while size := int(self.rfile.readline().split(b";")[0], 16):
            body += self.rfile.read(size)
            self.rfile.readline()
        while self.rfile.readline().strip():
            pass
        return b"chunked:" + body

    def respond(self):
        body = self.read_body().decode("utf-8", "replace")
        request = f"{self.command} {self.path} {body}"
        answer = {"status": 404}
        with self.server.lock:
            self.server.seen.append((self.command, self.path, self.headers, body))
            for candidate in self.server.answers:
                if candidate.get("count") != 0 and re.search(candidate["match"], request):
                    answer = candidate
                    if "count" in answer:
                        answer["count"] -= 1
                    break
        data = answer.get("body", "").encode()
        self.send_response(answer.get("status", 200))
        for name, value in answer.get("headers", {}).items():
            self.send_header(name, value)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(data)

    do_GET = do_PUT = do_POST = do_DELETE = do_HEAD = respond


class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True


def receive(connection, size):
    data = b""
    while len(data) < size:
        part = connection.recv(size - len(data))
        if not part:
            raise ConnectionError("the client went away")
        data += part
    return data


def receive_message(connection):
    return receive(connection, struct.unpack("!I", receive(connection, 4))[0] - 4)


class Postgres:
    """Takes a login with a password over TLS, records it and refuses it."""

    ERRORS = {
        "refuse": lambda user: ("28P01", f'password authentication failed for user "{user}"'),
        "other": lambda _: ("3D000", 'database "x" does not exist'),
    }

    def __init__(self, mode, files):
        self.mode, self.files, self.seen = mode, files, []
        self.socket = socket.create_server(("127.0.0.1", 0))
        self.port = self.socket.getsockname()[1]
        threading.Thread(target=self.accept, daemon=True).start()

    def accept(self):
        while True:
            try:
                connection, _ = self.socket.accept()
            except OSError:
                return
            threading.Thread(target=self.serve, args=(connection,), daemon=True).start()

    def serve(self, connection):
        encrypted = False
        while True:
            message = receive_message(connection)
            code = struct.unpack("!I", message[:4])[0]
            if code == 80877103:  # SSLRequest
                connection.sendall(b"S")
                context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
                context.load_cert_chain(self.files / "postgres.crt", self.files / "postgres.key")
                connection, encrypted = context.wrap_socket(connection, server_side=True), True
            elif code == 80877104:  # GSSENCRequest
                connection.sendall(b"N")
            elif code == 80877102:  # CancelRequest
                return
            else:
                break
        fields = [field.decode() for field in message[4:].split(b"\0")]
        startup = dict(zip(fields[::2], fields[1::2]))
        startup = {name: startup.get(name) for name in ("user", "database")}
        connection.sendall(b"R" + struct.pack("!II", 8, 3))  # AuthenticationCleartextPassword
        receive(connection, 1)
        password = receive_message(connection)[:-1].decode()
        self.seen.append(f"login encrypted={encrypted} {startup} {password}")
        code, text = self.ERRORS[self.mode](startup["user"])
        error = f"SFATAL\0VFATAL\0C{code}\0M{text}\0\0".encode()
        connection.sendall(b"E" + struct.pack("!I", len(error) + 4) + error)
        connection.close()


def describe(request):
    """A request in one line, without what is new in every request."""
    method, path, headers, body = request
    signature = re.search(r"Credential=([^/]*)/\d+/([^,]*), SignedHeaders=([^,]*)",
                          headers.get("authorization", ""))
    try:
        body = json.dumps(json.loads(body), sort_keys=True)
    except ValueError:
        pass
    signed = " ".join(signature.groups()) if signature else headers.get("authorization")
    return f"{method} {path} {body} [{signed}] {headers.get('content-type')}"


def without_random(text):
    """Replaces the times, random names and versions in a text."""
    def hours_from_now(match):
        moment = re.sub(r"%20|\+", " ", match[0].replace("%3A", ":"))[:19]
        seconds = calendar.timegm(time.strptime(moment, "%Y-%m-%d %H:%M:%S")) - time.time()
        return f"<now + {round(seconds / 3600)} h>" if 0 < seconds < 3_600_000 else match[0]

    value = r"(=|: ?|</Key>\s*<Value>|\": \"|&Tags\.member\.\d+\.Value=)"
    for pattern, replacement in [
        (r"(created-by-version" + value + r")(v[\d.]+|[0-9a-f]+)", r"\1<version>"),
        (r"(duckdb-session-id" + value + r")[0-9a-f]{12}", r"\1<session>"),
        (r"-[0-9a-f]{12}\b", "-<random>"),
        (r"expiration_epoch_ms=1[78]\d{11}", "expiration_epoch_ms=<soon>"),
        (r"aws-sdk-cpp-\d+", "aws-sdk-cpp-<time>"),
        (r"RoleSessionName=(\d{13}|[0-9A-F-]{36})", "RoleSessionName=<random>"),
        (r"X-Amz-Date=\d+T\d+Z", "X-Amz-Date=<time>"),
        (r"%2F\d{8}%2F", "%2F<day>%2F"),
        (r"X-Amz-Signature=[0-9a-f]{64}", "X-Amz-Signature=<signature>"),
    ]:
        text = re.sub(pattern, replacement, text)
    return re.sub(r"20[23]\d-\d\d-\d\d(?: |%20|\+)\d\d(?::|%3A)\d\d(?::|%3A)\d\d(\.\d+)?",
                  hours_from_now, text)


def run(shell, setup, case, files):
    postgres = Postgres(case["postgres"], files) if "postgres" in case else None
    server = Server(("127.0.0.1", 0), Handler)

    def fill(text):
        text = text.replace("{port}", str(server.server_port)).replace("{files}", str(files))
        text = text.replace("{missing}", str(files / "missing"))
        return text.replace("{postgres}", str(postgres.port)) if postgres else text

    server.answers = json.loads(fill(json.dumps(case.get("answers", []))))
    server.seen, server.lock = [], threading.Lock()
    threading.Thread(target=server.serve_forever, daemon=True).start()
    environment = {name: value for name, value in os.environ.items() if not name.startswith("AWS_")}
    environment |= {
        "AWS_CONFIG_FILE": str(files / "missing"),
        "AWS_SHARED_CREDENTIALS_FILE": str(files / "missing"),
        "AWS_ACCESS_KEY_ID": "AKID",
        "AWS_SECRET_ACCESS_KEY": "SECRET",
        "AWS_REGION": "us-east-1",
        "AWS_EC2_METADATA_DISABLED": "true",
        "AWS_ENDPOINT_URL": f"http://127.0.0.1:{server.server_port}",
        "TZ": "UTC",
    }
    for name, value in case.get("environment", {}).items():
        environment.pop(name, None)
        if value is not None:
            environment[name] = fill(value)
    with tempfile.TemporaryDirectory() as secrets:
        statements = [*setup, "LOAD httpfs;", "LOAD aws;", f"SET secret_directory='{secrets}';",
                      *map(fill, case["sql"])]
        done = subprocess.run([*SANDBOX, shell, "-no-agent", "-list", "-unsigned"],
                              input="\n".join(statements) + "\n", capture_output=True, text=True,
                              env=environment, cwd=files, timeout=120)
    server.shutdown()
    server.server_close()
    requests = [without_random(describe(request)) for request in server.seen]
    regions = {re.search(r"[^/ ]*(?=/[^/]*/aws4_request)", request) for request in requests}
    if len({region[0] for region in regions if region}) > 1:
        requests.sort()  # each region is asked by a thread of its own
    if postgres:
        postgres.socket.close()
        # A client may try a second time without TLS.
        requests += sorted(set(postgres.seen))
    text = re.sub(r"\x1b\[[\d;]*m", "", "\n".join([done.stdout, done.stderr, *requests]))
    if postgres:
        text = text.replace(str(postgres.port), "<postgres>")
    text = text.replace(str(server.server_port), "<port>").replace(str(files), "<files>")
    return without_random(text.replace(secrets, "<secrets>")).splitlines()


def main():
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--duckdb", required=True, help="DuckDB's shell")
    parser.add_argument("--duckdb-extensions", required=True,
                        help="extension directory with DuckDB's aws, httpfs and postgres_scanner")
    parser.add_argument("--roastedduck", required=True, help="our shell")
    parser.add_argument("--case", action="append", help="only cases whose group/name has this text")
    parser.add_argument("--jobs", type=int, default=6)
    args = parser.parse_args()
    setup = [f"SET extension_directories=['{args.duckdb_extensions}'];"]
    groups = json.loads(Path(__file__).with_name("requests.json").read_text())
    cases = {f"{group}/{case['name']}": case for group, cases in groups.items() for case in cases}
    if args.case:
        cases = {name: case for name, case in cases.items() if any(text in name for text in args.case)}

    with tempfile.TemporaryDirectory() as directory:
        files = Path(directory).resolve()
        for name, text in FILES.items():
            (files / name).write_text(text)
        subprocess.run([shutil.which("openssl"), "req", "-x509", "-newkey", "rsa:2048", "-nodes",
                        "-keyout", files / "postgres.key", "-out", files / "postgres.crt",
                        "-days", "2", "-subj", "/CN=localhost"], check=True, capture_output=True)

        def compare(case):
            expected = run(args.duckdb, setup, case, files)
            actual = run(args.roastedduck, [], case, files)
            return [line for line in difflib.unified_diff(expected, actual, "DuckDB", "roastedDuck",
                                                          lineterm="", n=0)]

        with ThreadPoolExecutor(args.jobs) as pool:
            results = dict(zip(cases, pool.map(compare, cases.values())))

    unexpected = 0
    for name, difference in results.items():
        if bool(difference) != (name in DIFFERENCES):
            unexpected += 1
            print(f"== {name}", *(difference or ["the same, but a difference is expected"]), sep="\n")
    same = sum(not difference for difference in results.values())
    print(f"{len(results)} cases: {same} the same, {unexpected} not as expected")
    raise SystemExit(unexpected > 0)


if __name__ == "__main__":
    main()
