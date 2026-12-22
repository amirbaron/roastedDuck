# Tests of the aws extension

All of these run DuckDB 2.0.1 with its published `aws` extension next to roastedDuck and compare the
two. They use made-up keys and servers on this machine. None needs an AWS account, and none says
anything about the behaviour of the real services.

| Script | What it compares |
|---|---|
| `upstream.py` | DuckDB's own SQL tests of the extension, unchanged, with the servers, files and variables of its CI |
| `upstream_identity.py` | its SQL tests for web identity and RDS, which need an STS service with TLS |
| `requests_control.py` | results, errors and every request of each function, secret, resource type and `ATTACH` type, against a server with scripted answers (`requests.json`) |
| `metadata_control.py` | credentials of containers (ECS) and instances (IMDS) |
| `sts_control.py` | roles: `AssumeRole`, with a check of the whole signature |
| `web_identity_control.py` | `AssumeRoleWithWebIdentity` |
| `sso_session_control.py` | the token cache of SSO, its refresh and what is written back |
| `network_control.py` | S3 reads and writes with a profile's keys, and keys that expire during a query |
| `interrupt_control.py` | Ctrl+C while a `credential_process` runs, only for roastedDuck (`--extension azure`: the Azure CLI) |

Each script lists its arguments with `--help`. `--case` picks single cases. Put `--out` on a disk with
room; the scripts want a directory that does not exist yet. The scripts with `--tools` and
`upstream*.py` need the Python environment of `scripts/local-services`. Local services run once per
machine: start one script at a time.

`requests_control.py` declares the cases where the two are meant to differ, each with its reason. All
others have to agree.

## Keeping requests on this machine

DuckDB's extension uses the AWS SDK for C++, which asks the fixed names of AWS unless a test says
otherwise. `requests_control.py` and `upstream.py` therefore put themselves into a macOS sandbox that
lets no connection leave the machine. Start the others in the same one:

```sh
sandbox-exec -p '(version 1)(allow default)(deny network-outbound)
  (allow network-outbound (remote ip "localhost:*"))
  (allow network-outbound (remote unix-socket))' python3 scripts/aws-tests/sts_control.py …
```

## The transport adapter

`oracle_transport.c` is a library for macOS that is loaded into the test runner. It leads a list of
AWS names and addresses to local ports, and adds the certificate of the test to what the process
trusts. Signatures, host names and certificates are still verified. The names, trust store and proxies
of the system do not change, and the library is no part of roastedDuck.

```sh
clang -dynamiclib -O2 -Wall -Wextra -Wno-deprecated-declarations \
  scripts/aws-tests/oracle_transport.c \
  -framework Security -framework CoreFoundation -framework Network \
  -o "$artifacts/transport.dylib"
scripts/sign.sh "$artifacts/transport.dylib"
```

The scripts that need it run both engines in `slt`: macOS does not load the adapter into DuckDB's
signed shell. `--bad-ca` and `--bad-host` (`--transport-negative` in `upstream_identity.py`) show that
a server with a wrong certificate gets no request with keys.

`upstream_identity.py` makes a link at `/tmp/duckdb-oidc-test-token`, the path that the SQL test has,
and removes it at the end. It stops if something is there already.
