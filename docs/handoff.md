1.5.6.post4 publication, November 17, 2026:
roastedDuck 1.5.6.post4 is public on GitHub Releases, PyPI and the Homebrew tap,
from commit a8ff63a8. Record and links: `docs/release-post4-20261117.md`. Two
producer attempts failed first and are explained there: a GitHub API rate limit in
the notice collector (fixed in #16) and a real VSS pending-query race (fixed in #17).
Release helpers used for this release are in `.context/post4-*.py` and
`.context/assemble-post4-release.py`; artifacts are under
`.context/artifacts/release-post4/`. ottawa's `.context/artifacts` directory is empty
(since 2026-11-16), so the helpers use release-post3's authenticated copies of the
signing certificate, the Swift case list and the C++ interop consumer.

Open after the release: PostgreSQL connection-error wording (libpq style), the four
no-op debug verification pragmas, and two moderate Dependabot alerts in
`scripts/local-services/package-lock.json` (test emulator tooling, not shipped).

PostgreSQL SASL selection checkpoint, November 16, 2026:
The vendored PostgreSQL client no longer answers a `SCRAM-SHA-256-PLUS`-only
offer with plain `SCRAM-SHA-256` when `channel_binding=disable`; it fails as libpq
does. `scripts/postgres-tests/sasl_control.py` (owned protocol fixture, 11
scenarios) shows the same selected mechanism, GS2 header and failure reason on
both engines (`qv-fable-1/pg-sasl-2`, `qv-fable-1/pg-gates-1/sasl`). The same
gate run repeats the OAuth, CRL, debug, RDS, pool, secret, unified-scan, version
and attach controls and all 152 originals on both engines: 145 pass, the same 7
skips (`qv-fable-1/pg-gates-1`). Native tests and strict Clippy pass
(`qv-fable-1/f-native`, `f-clippy-1.log`). `sasl-conformance-6/`: full core
corpus on this source, 4845 pass, 33 skip, 19 fail, no status change. This is the
last engine change of the session; the five-extension sweep below ran one commit
earlier, and only the PostgreSQL client changed since.

Open, found by that control and recorded in `extensions/postgres_scanner/SPEC.md`:
failed connections are worded by roastedDuck's client, not as libpq words them
(no `Unable to connect to Postgres at "<dsn>": connection to server at ...`
prefix), and a failed ATTACH makes one connection attempt where the reference
makes two.

HTTPFS original-inventory checkpoint, November 16, 2026:
All 132 pinned HTTPFS originals have a retained verdict on both engines
(`httpfs-originals-audit-5.json`): 116 exercised and passing on both, 5 disabled
upstream, 3 setup-only, 3 with the same non-pass on both engines
(`test_csv_httpfs.test` public HTTP 500, `autoloading_filesystems.test` DNS error
text, `http_proxy.test` stale last expectation), 1 failing only on the C++ oracle
(`upload_large_file.test_slow`, out of memory) and 4 autoloading originals that
fail on roastedDuck by design (bundled extensions autoload without an install;
see `conformance/divergences.md`).

Engine changes in this checkpoint: S3 open/read errors use upstream's S3 text
(19 paired MinIO cases equal, `qv-fable-1/s3-error-{cpp-1,rust-2}`); a region
redirect logs upstream's warning; `SET`, `RESET` and `current_setting()` on a
bundled extension's setting autoload it. Test fixtures: `upstream_s3.py`
`--public-host` and `--repository-extensions`, owned forward proxies, core data
copies, and `s3_error_control.py`. The transport adapter with public-host support
is `httpfs-services/s3_transport-2.dylib`; the earlier dylib is untouched.

Evidence: `.context/artifacts/popular-extensions/qv-fable-1/d-regression-1/`
(`results.json` lists every step: nine paired controls equal to C++, and the
original cohorts), `qv-fable-1/d-native`, `d-native-2`, `d-native-3`
(httpfs 22 tests, extension autoload 11), `qv-fable-1/d-clippy-2.log`, and
`inventory-conformance-5/`: full core corpus on commit e949beea, 4845 pass,
33 skip, 19 fail, no status change.

All five inventories on that one build (signed debug binaries of e949beea),
C++ oracle and roastedDuck side by side:

| Extension | Originals | Both pass | Other verdicts (identical on both engines unless noted) |
| --- | ---: | ---: | --- |
| ICU | 63 | 63 | none |
| Azure | 27 | 27 | none |
| AWS | 21 | 20 | `aws_secret_refresh.test` fails on both; `aws_secret_aws.test` passes with the httplib client and skips on an HTTP error text with curl |
| PostgreSQL | 152 | 145 | 7 skips for missing prerequisites (three concurrent, OAuth token, PostGIS, RDS IAM, detach prepared) |
| HTTPFS | 132 | 116 | 5 disabled upstream, 3 setup-only, 3 shared non-passes, 1 C++-only out-of-memory, 4 by-design autoloading failures on roastedDuck |

Receipts: `qv-fable-1/sweep-1/` (ICU, AWS, Azure), `qv-fable-1/sweep-1b/`
(AWS httplib, PostgreSQL) and `qv-fable-1/d-regression-1/` with
`httpfs-originals-audit-5.json` (HTTPFS). Controllers: `.context/final-sweep.py`
and `.context/check-read-buffer.py`. The inventories ran while the core corpus
was running; nothing flaked.

Local package checks on the same source (commit 900cf598 adds only the smoke
script):
- Native tests of every changed crate (`qv-fable-1/final-native`): 74 test
  binaries, 445 passed, 4 ignored. One persistence test compares timestamps in
  UTC and fails in the local zone; the same binary passes with `TZ=UTC`, which
  the project's controllers set (`tz-note.json`).
- A wheel built locally with maturin 1.16.0 for CPython 3.13 on macOS arm64
  (`qv-fable-1/wheel/dist`, not a release artifact) installs into a fresh
  environment and passes `scripts/release/smoke_python.py`, which now also loads
  icu, httpfs, aws, azure and postgres_scanner and checks each offline.
- `qv-fable-1/wheel/journey-3`: the installed wheel writes and reads Parquet, CSV
  and partitioned data on owned MinIO, attaches an owned PostgreSQL 17 over
  verified TLS, moves rows between the two in both directions, and sorts with an
  ICU collation. Controller: `.context/installed-python-journey.py`.

Not done in this session: the Linux and Apple builds, the full wheel matrix and
the other client packages, which the release workflows produce from a pushed
commit, and publication. The branch has not been pushed since f135c6f8.
Pushing, dispatching the release workflows and publishing to PyPI or Homebrew
need the owner's explicit go-ahead.

HTTPFS read-buffer checkpoint, November 16, 2026 (commit 6b24448a):
HTTP, S3 and HuggingFace handles opened without direct I/O have the pinned
`HTTPFileHandle` read buffer (1 MiB doubling to 32 MiB while reads stay
sequential; larger reads go direct). `read_text`/`read_blob` open a file once and
read remote content with direct I/O through the external file cache. Remote JSON
uses upstream's read sizes (whole requests uncompressed; a ten-byte header then
32 KiB blocks under gzip). Remote CSV keeps its handle across `Reset`. The
separate HTTP stream reader is gone.

Evidence under `.context/artifacts/popular-extensions/`:
- `qv-fable-1/read-buffer-{cpp-2,rust-3}` and `qv-fable-1/c-regression-1/read-buffer`:
  15 paired cases equal, including every request and the cached ranges.
- `qv-fable-1/c-regression-1/`: download (18), connection pool (19 + sockets),
  logging (42 + requests), diagnostics (45), cache boundary (23), verifier (78)
  and error controls all equal to their C++ receipts; originals: metadata 24,
  S3 basic 26, large S3 8, pool 2 and public slow 13 pass. The two former
  request-count failures (`internal_issue_6807`, `external_file_cache_read_blob`)
  pass on both engines.
- `qv-fable-1/c-native`: native tests for httpfs (19, four new for the buffer),
  json and csv; `qv-fable-1/c-clippy-1.log`: strict Clippy.
- `read-buffer-conformance-4/`: full core corpus, 4845 pass, 33 skip, 19 fail,
  no status change against conformance-3.
- `httpfs-originals-audit-4.json`: 107 exercised originals pass both engines,
  5 upstream-disabled, 3 setup-only, 17 unresolved at this commit.

Known shared results, unchanged by this work: `test_csv_httpfs.test` skips on
both engines (csvbase.com answers HTTP 500); `test_load_other_extensions.test`
needs the public extension repository and passes on both there.

Query-verification and HTTP file-info checkpoint, November 16, 2026:
`PRAGMA enable_verification` now runs the regular SELECT verifiers of DuckDB
1.5.6's `ClientContext::VerifyQuery` (commit c294d34f): original, copied,
deserialized, unoptimized, no-operator-caching, re-parsed, prepared and EXPLAIN,
with upstream's comparison and mismatch text. The prepared verifier replaces
constants exactly where `ParsedExpressionIterator` enumerates them. A template
type bound to an unresolved parameter raises the parameter-not-resolved error
instead of crashing prepared `switch()` calls. (Superseded by M6: DuckDB 2.0.1 dropped
this verification for `debug_verify_statement`; `verify_external`, `verify_fetch_row`
and `verify_serializer` are gone and `verify_parallelism` is real. See
`docs/v2.0-m6-settings-explain.md` and `conformance/divergences.md`.)

HTTP file info follows `HTTPFileHandle::LoadFileInfo` (commit 1d3417cb): the
`bytes=0-1` probe only follows a HEAD that is not 200 (never 404/301), and a 200
without a length downloads the file. This repaired the core original
`test/extension/install_extension_httpfs.test`, which reads `https://duckdb.org/`
(no Content-Length, Range ignored) and had regressed when completed range
responses started being checked for surplus data.

Evidence, all under `.context/artifacts/popular-extensions/`:
- `query-verification-conformance-3/`: full core corpus on this source, 4897
  files: 4845 pass, 33 skip, 19 fail, 0 crash, zero ratchet regressions. The source
  fixture is the conformance-2 one, re-checked against every manifest and overlay
  hash (`fixture-check.json`). `conformance/passing.txt` is unchanged; 21 newly
  passing files are still unrecorded and wait for the final freeze.
- `qv-fable-1/verify-{cpp,rust}-2`: 78 paired C API verifier records, equal.
- `qv-fable-1/diagnostics-rust-1` equals `httpfs-diagnostics-cpp-2` (45 records),
  so the verified cold disabled-filesystem bind now matches too.
- `qv-fable-1/download-{cpp,rust}-1`: 18 download/file-info records with request
  receipts, equal. `qv-fable-1/native-verification`: 2 native tests.
  `qv-fable-1/clippy-2.log`: strict Clippy for roastedduck, httpfs and planner.
The earlier conformance-2 run is retained with its four status changes; two were
real (prepared `switch()` crash, SUMMARIZE names), one was the HTTP regression
above and one was a `require disk_space 40gb` skip while the SSD was nearly full.

Next: the HTTP handle read buffer and single-open `read_blob`, which the two
failing public slow HTTPFS originals need; then the remaining HTTPFS originals,
final inventories for all five extensions, and the final core/platform/package
gates. Working notes: `.context/query-verification-next.md`.

HTTPFS connection-pool checkpoint, November 16, 2026:
Real database-local HTTP client pooling is implemented. Clients are acquired on
first I/O, shared by file/stream clones and returned on last lease close. Idle
entries are bounded at256; backend resets reject returning old-generation leases.
Transport configurations remain isolated; timeouts apply per request. HTTPFSInfo
hit/miss events reflect actual acquisitions. Default/NULL setting metadata matches
C++. Azure's separate transport does not enter this HTTPFS pool.

All19 owned scenarios match C++ SQL outcomes, settings, cache events and independent
wire receipts, including exactly10 accepted TCP connections each. Controls cover
shared DB connections, credential replacement/removal, timeouts, proxies, disabling/
re-enabling and backend resets. Both unchanged HTTP and S3 cache originals pass.
The first Rust control exposed a real issue despite matching cache logs: exact
range reads dropped bodies before EOF and closed sockets. Finalizing their decoders
now returns the sockets to ureq's idle pool; streaming ranges finalize likewise.
Failed exploratory receipts remain; no log-only fake acceptance.

All26 S3 and24 metadata raw-status regressions pass Rust;8 paired diagnostics,
10 paired download scenarios and42 logging records/request sequences match.
All15 native HTTPFS tests and strict Clippy2 pass. Final signed pool-build5 is
qualified by pool-rust-5 and upstream-pool-2. No new dependencies or default-off
build gate. Receipt: .context/artifacts/popular-extensions/httpfs-pool-verification.json.

Retained aggregate is now97 active originals passing both engines,5 upstream
mode-disabled files and30 active unresolved: httpfs-originals-audit-3.json. It is
not a frozen full sweep. Query verification remains a genuine engine gap, not an
accepted waiver; shared csvbase HTTP500 and C++ large-upload OOM remain explicit.
Next: query verification and remaining fixtures, then frozen core/platform/package
qualification and PyPI/Homebrew/Core publication. All owned jobs/services stopped.
No new publication. packaging/ untouched. See .context/httpfs-acceptance-next.md.

HTTPFS diagnostics/logging checkpoint, November 16, 2026:
Four more unchanged active originals pass both engines: ca_cert_file, globbing,
file_system_logging and http_logging. The retained audit is now95 active passing
both,5 upstream-disabled and32 active unresolved; not a frozen full sweep.
Receipt: .context/artifacts/popular-extensions/httpfs-observability-verification.json
and httpfs-originals-audit-2.json. All owned jobs/services stopped. No publication.

HTTP response logs preserve actual wire header spelling through a bounded128KiB
observer after TLS decoding. It observes names only; ureq still validates/parses
HTTP. Interim/redirect responses and duplicate names are covered. Generic HTTP
file handles now emit OPEN/READ/CLOSE events through the existing filesystem logger.
Invalid CA-file errors distinguish curl/httplib; glob errors match pinned text.
The deprecated HTTP logging setting now applies its manager side effects and an
independent per-client flag; Azure logging retains its separate controls.

Secret initialization retains upstream's partially registered memory storage on
failure. duckdb_secrets enumeration now occurs during execution, matching errors
and prepared-query visibility without weakening filesystem permission checks.
The45-record diagnostic control matches44 records. The sole mismatch is verified
cold HTTP binding: C++ query verification triggers a second bind after an initial
permission failure, exposing duplicate memory-storage registration. Rust still
reports the first permission failure because enable_verification is a no-op.
The unchanged disabled-filesystem original remains FAIL, explicitly documented in
conformance/divergences.md. Do not fake an error-kind rewrite or call this accepted.

All42 logging records AND independent request receipts match;13 native HTTPFS
checks and strict all-target Clippy pass. All24 metadata originals pass both;
26 S3 regressions pass Rust;24 transaction cases/412 C API records match;4 targeted
core filesystem/secret originals pass both. Source/expected SQL stays unchanged.
Final signed observability-build5 and logging-{cpp,rust}-2 include the final flag
interaction check (re-enable global manager while client HTTP logging stays false).
Most earlier receipts use build4; the last changes remove a redundant no-op arm
and honor that client flag. Final frozen qualification still remains pending.

NEXT: real HTTP connection pooling plus HTTPFSInfo events (the remaining public
cohort feature gap), then query verification and remaining original fixtures.
See .context/httpfs-acceptance-next.md. Keep AWS/Azure/ICU/PostgreSQL, final core,
platform/package/PyPI/Homebrew/Core acceptance in scope. packaging/ untouched.

HTTPFS download/attachment/public checkpoint, November 15, 2026:
Owned large S3 originals now pass8/8 on Rust; C++ passes7 across receipts. Its
unchanged upload_large_file.test_slow exceeds the test's2.5GB memory limit with
this Mac's14 default threads. Preserve the raw failure; no SQL, memory limit or
thread default was weakened. The oracle shim now permits authenticated TPCDS
loading, closing its former prerequisite skip. All17 selected attachment/local
HTTP/encryption originals pass both engines across receipts; the nonexistent
extension-install test needs its public endpoint's real404, not denied DNS.

HTTP force_download/force_download_threshold now use statement-scoped downloads
in accounted, spillable Rust buffers. Range mismatches exhaust retries before
fallback; warnings, disabled fallback and mismatched HEAD lengths match controls.
HTTP/S3 FileExists follows upstream's catch-failure-as-absent behavior, allowing
presigned DB attachments without authorization to read their optional WAL URL.
Actual reads retain failures. Native tests prove bounded-memory spill reads and
cleanup after a partial download disconnect; all11 HTTPFS tests pass. Ten paired
HTTP controls match results, warnings, errors and request sequences after only
owned-port/build-source-ID normalization. Strict Clippy passes. The original50
raw-status cohort passes again on Rust after these changes.

A fresh29-file public cohort gives C++28pass/1skip and Rust22pass/4fail/3skip.
Rust's unresolved cases: connection-caching option/implementation; FileSystem
logs; response header case and enable_http_logging; CA-file error context;
glob error kind/text; LocalFileSystem-disabled path. The shared CSV skip is an
actual HTTP500 from csvbase.com. Its raw ignored errors are retained in logs.
The CA fixture should also copy the pinned README.md before asserting its failure.

Coverage audit correction: five source originals disable all SQL with mode skip.
Their SLT PASS verdicts remain raw but do not qualify exercised coverage. One
(secret_types_function) was included in the earlier50 count. Current aggregate:
91 active originals pass both engines;5 upstream-disabled;36 active unresolved.
Raw latest: Rust96pass/4fail/3skip/29not-run; C++101pass/1fail/1skip/29not-run.
This is retained per-file evidence across candidates, not a frozen full sweep.
See httpfs-originals-audit-1.json and httpfs-download-verification.json under
.context/artifacts/popular-extensions. No publication or full-goal completion.

Final signed build4 differs from the extensively tested build3 only in the exact
upstream force_download_threshold description; the two setting rows were checked
against C++ afterwards. All owned jobs/services stopped at this checkpoint.
Next: close the six public-cohort Rust gaps, then remaining public slow/S3/proxy/HF
and local-repository originals. Keep core/platform/package/PyPI/Homebrew/Core
acceptance in scope. Notes: .context/httpfs-acceptance-next.md. packaging/ untouched.

HTTPFS owned S3 checkpoint, November 15, 2026:
All26 selected unchanged S3 originals pass on both engines against owned MinIO.
The fixture uses pinned source-built/signed MinIO and mc, per-run config/data,
real signature/version checks, and child-local hostname/port mapping. No Docker,
system DNS/routes, user service or cloud resource changes. All services stopped.

Rust now retains HTTP metadata per statement or in the opt-in database cache,
including S3 version and region. Writes invalidate the selected scope; ETag
mismatch evicts stale metadata. Listing hints avoid redundant HEAD requests.
HTTP logging uses unique case-insensitive headers and the engine user agent;
literal URL spaces are encoded while preserving existing escapes. The generic
FunctionClient query cache resets at the start of each statement.

All23 two-connection cache records match C++; the prior24 metadata/secret originals
pass again on Rust. All9 native HTTPFS tests and strict all-target Clippy pass.
Receipts are under
.context/artifacts/popular-extensions/httpfs-s3-verification.json. Failed exploratory
runs remain, including the control corrected after C++ demonstrated the cache
setting is database-wide. No original SQL/assertions changed.

HTTPFS's retained original inventory is now50/132, leaving82. Next run the large
MinIO cohort and supply authentic generated DB/presigned fixtures, then HTTP,
proxy/public/HF originals. See .context/httpfs-acceptance-next.md and
.context/httpfs-remaining-originals.json. Final core/platform/package qualification
and PyPI/Homebrew/Core delivery remain open; whole goal remains active. No new
publication or live-provider acceptance. Preexisting packaging/ remains untouched.

ICU and HTTPFS acceptance checkpoint, November 15, 2026:
Fresh ICU acceptance passes all63 unchanged original files on both engines, with
no failures/skips. The inventory was regenerated from the pinned source and has
no omitted extension-local SQL files. LOCAL_EXTENSION_REPO is scoped only to its
requiring original; setting it globally changes runner mode and was an invalid
fixture configuration (the failed run is retained). Signed ICU/JSON packages now
supply the local-repository prerequisite. Original SQL and assertions are intact.

Exact Unicode differential output matches72,473 sort keys over137 locale/tag forms
and528 strings plus NULL. All82 public C API collation records match, including
values, metadata and errors; all6 ICU native tests pass. The embedded ICU66 data
SHA256 remains9b5516e7609c98b7e25b6ed27ae60ae2ae49ebe1386fa8ef3bccb37b9df3d5ac.
Receipt: .context/artifacts/popular-extensions/icu-verification.json. This refresh
is bounded; it does not claim a rerun of the earlier62-million-key stress set.

The first HTTPFS cohort now passes all24 unchanged metadata/secret originals on
both engines, including6 authentic historical secret files verified from the
source archive with private file permissions. Fixes preserve method/URL context
and curl/httplib reasons for DNS/timeouts, remove a redundant secret-cast wrapper,
and fold local storage identifiers for DROP SECRET. The HuggingFace cache uses an
owned token rather than an explicitly missing file. All8 paired diagnostics match,
all24 transaction cases/412 public C API records match (only owned paths/ports
normalized), all9 HTTPFS native tests and strict Clippy4 pass. Receipt:
.context/artifacts/popular-extensions/httpfs-metadata-verification.json.

HTTPFS still has108 original files outside this first cohort. The upstream MinIO/
mc native downloads return410; pinned source archives and an authenticated Go1.24.2
toolchain are on the SSD under popular-extensions/httpfs-services. Both source-built
tools now compile, are signed and execute --version; build-verification.json records
source pins and binary hashes. Their build label is DEVELOPMENT.GOGET, not an
unmodified official binary. No active job remains. No Docker daemon, system DNS/
routes or global toolchain setting changed. See .context/httpfs-acceptance-next.md.

The whole five-extension goal remains active. Fresh combined service inventories,
remaining prerequisites/transport scope, final core/platform/package checks and
PyPI/Homebrew/Core publication are still required. Preexisting packaging/ remains
untouched. No new public release is claimed.

AWS assume-role/web-identity checkpoint, November 15, 2026:
STS client region is now separate from the generated secret's region. The client
uses the pinned SDK default-region precedence and default base credentials;
profile/config roles and external IDs follow the extension's selection. AssumeRole
requests use900-second sessions and the pinned generated session-name shape.
Returned credentials omit expiry like the C++ provider; empty keys are rejected.

Web identity resolves each role/token override through the source's environment
and profile rules. Explicit providers use CRT's AWS_PROFILE selection and generated
uppercase UUID session names unless SQL supplies one; SQL PROFILE is not forwarded.
The default chain uses the C++ constructor's AWS_DEFAULT_PROFILE precedence and
can use environment/profile session names. Its region precedence is distinct from
the explicit provider. Missing region does not become valid merely because the
secret specifies REGION. No process environment is mutated to implement this.

All15 paired signed-STS scenarios (30 records),21 paired web-identity scenarios
(42 records) and8 bad-CA/wrong-host rejection records pass. Both engines use real
TLS to owned endpoints; every STS signature is independently checked. The original
identity files still pass unchanged on both engines. SQL31, network4/17 SigV4
requests, 5 native checks/2 signed targets (13 isolated provider cases) and
Clippy2 pass. Receipt: .context/artifacts/popular-extensions/aws-role-verification.json.
The final code cleanup only replaces the equivalent duration expression; a final
signed control verifies900 seconds. Individual receipts retain image hashes.
No locked package/version or C/C++ product dependency was added. All owned jobs/
services stopped. Failed exploratory receipts remain; no live IAM claim is made.

The original AWS count remains20/21 across retained runs, including one shared
refresh failure. Next consolidate acceptance across all five extensions: ICU's
63-file fresh inventory and HTTPFS's132 originals have not been closed by the
recent provider work. Azure27 and PostgreSQL145/7 retain their stated scopes.
Then finish remaining prerequisite/transport gaps, frozen core, platform/package
checks and PyPI/Homebrew/Core delivery. Goal remains active; no new publication.
See .context/popular-final-acceptance-next.md and .context/aws-next-control.md.

AWS metadata-provider checkpoint, November 15, 2026:
ECS/container credentials now match optional session-token and invalid/missing
expiry behavior. Expired ECS credentials can create a secret but do not expose
usable key fields, as upstream. Empty access keys are rejected. Relative URI
precedence, invalid relative paths and empty relative/token-file variables are
handled without mutating process environment; the exceptional direct path applies
HTTP URI/address and header validation. The normal path retains SDK validation
and token-file handling, with the pinned one-retry policy and metadata timeout.
Malformed credential responses do not consume additional retries.

IMDS credentials use the existing Rust connector for v2 tokens, first-role lookup,
v1 fallback,400-token rejection and the pinned disabled/explicit-instance behavior.
An explicit instance chain resolves even when the default-chain metadata flag is
off. Instance-profile credentials omit response expiry like the C++ loader and
reject InternalServiceException. Default-chain ECS failure does not fall through
to IMDS. No new HTTP stack, locked package/version or C/C++ product dependency
was added.

All38 paired scenarios/76 records pass on final signed images. SQL outcomes,
credential exposure, auth headers, retry counts and timeouts are checked. Relative
URI tests use process-local mapping of fixed metadata IPs to an owned service;
no system routes/DNS changed. The original web-identity/RDS files pass unchanged
on both engines. Offline SQL31, network4 with17 verified SigV4 requests, 5 native
tests/2 signed targets (13 isolated provider cases), and strict Clippy3 pass.
Receipt: .context/artifacts/popular-extensions/aws-metadata-verification.json.
All owned jobs/services stopped; failed exploratory receipts remain.

The raw helper source suggested empty-token fallback for unreadable token files,
but the actual pinned oracle rejects those before HTTP; the implementation and
controls preserve that observed behavior. All metadata controls set an explicit
region. Legacy automatic-region, broader IPv6/profile flags and further failure/
cancellation variations remain outside this checkpoint. CREATE SECRET's region
selection ends at explicit/settings/env/profile sources; do not add an inferred
IMDS region to that path merely because the C++ client probes it internally.

Next: assume-role and web-identity profile fallback, remaining provider/PG
variations, then frozen full inventories/core, platform/packages and publication.
The original AWS headline stays20/21 across retained receipts, with one shared
unchanged-credential refresh failure. The goal remains active; no new release
or Homebrew Core acceptance. Notes: .context/aws-next-control.md.

AWS session SSO checkpoint, November 15, 2026:
Session SSO now follows the pinned SDK1.11.702 cache and refresh behavior in Rust.
It reads SHA1(session-name) under the configured credentials directory, refreshes
within600 seconds of token expiry, uses the cached OIDC region, and sends the
source's request fields. Registration expiry is retained but does not gate refresh,
as upstream. Failed/empty refreshes can keep a still-valid token and still rewrite
known cache fields. New tokens become active only after successful writeback;
read-only files keep the previous in-memory token. Unknown cache fields are dropped
on rewrite, dates use the pinned second-resolution representation, and rotated
refresh tokens are persisted/reused. Legacy caches remain non-refreshing.

Explicit CHAIN 'sso' without PROFILE no longer selects the default profile; the
default chain still does. AWS_DEFAULT_PROFILE takes precedence over AWS_PROFILE
in the owned profile lookup. Equal inline/session fields are accepted; conflicting
or missing session links retain the pinned legacy fallback behavior.

All25 paired scenarios (50 records) pass on final signed images. They include
refresh-window boundaries, expired tokens/registrations, rejected/empty refresh,
expired responses, write failure with valid/expired previous tokens, cache reuse,
profile precedence and legacy fallback. The original web-identity/RDS files pass
unchanged on both engines. Offline SQL31, network4 with17 independently verified
SigV4 requests, 5 native tests/2 signed targets (13 isolated provider cases), and
strict Clippy2 pass. Receipt: .context/artifacts/popular-extensions/aws-sso-session-verification.json.
No locked package/version or C/C++ product dependency was added.

All services/jobs stopped. The first experimental CLI fixture was rejected by
macOS hardening; the final fixture uses the established signed SLT oracle harness,
with the official binary unchanged. Failed exploratory receipts remain. This
is owned-service qualification, not live SSO acceptance. The retained AWS original
inventory stays20 passes plus the shared unchanged-credential refresh failure;
a final frozen full inventory is still required.

Next: ECS/container and IMDS controls, then assume-role/provider failures and the
remaining PG transport/prerequisite, core, platform/package, PyPI/Homebrew/Core
acceptance gates. Source pointers: .context/aws-next-control.md. Goal remains
active; no new public release.

AWS identity checkpoint, November 15, 2026:
Both previously unqualified AWS originals (web identity and RDS) now pass unchanged
on C++ DuckDB1.5.6 and Rust. Original hashes are checked. Owned STS/SSO services
validate the operation, role/token and account/role/bearer fields. RDS's original
only creates credentials; PostgreSQL signing/consumer fixtures remain separate.
Together with the earlier18, this brings the retained original inventory to20/21
passing. The remaining unchanged-credential refresh original keeps its shared
C++/Rust failure and unchanged SQL; it is not relabeled as a pass. This is not a
fresh full21-file run or live-AWS qualification.

Rust legacy SSO now reads its SHA1(startURL) token cache beside the configured
credentials file, matching the pinned C++ SDK1.11.702 instead of the Rust SDK's
home-directory assumption. Token presence, JSON/expiry validation, SSO region,
role response and credential expiry use the real provider path. Session-based
SSO still uses the SDK path and needs separate cache/refresh qualification.

The C++ oracle uses a test-only macOS transport adapter for fixed service hosts.
DNS/socket routing and CA injection are confined to that child; no system DNS or
keychain is modified. Bad-CA and wrong-hostname controls prove rejection before
an AWS request is sent. The helper is not linked into the product. Rust uses a
loopback HTTP endpoint override; this does not qualify its AWS TLS behavior.

All7 paired SSO cache controls pass, including missing, expired, malformed, empty,
invalid-expiry and rejected tokens. Offline SQL31, network4 with
17 independently checked SigV4 requests, 5 native tests/2 signed targets
(including13 isolated provider cases), and strict Clippy1 pass. No locked package
or version was added. Receipt: .context/artifacts/popular-extensions/aws-identity-verification.json.
All owned fixtures stopped. Failed exploratory fixture receipts are retained.

Next: advanced provider matrix (modern SSO cache/refresh, explicit/no-profile
selection, assume-role, ECS/IMDS), then remaining transport/prerequisite and final
core/platform/package/publication gates. Notes: .context/aws-next-control.md.
The all-five goal remains active; no new public release or Core acceptance.

PostgreSQL version/snapshot and CRL checkpoint, November 15, 2026:
Version detection now uses the pinned SELECT version()/RDS-settings probe for
both ATTACH and standalone scans, including UNKNOWN fallback on probe failure.
Numeric component parsing, Aurora/Redshift precedence and pre-8.3 enum visibility
follow upstream. Redshift forces text reads. Snapshot-export errors disable
sharing without resetting an aborted server transaction, so the later scan reports
the server's transaction failure as upstream does. The old-version recovery query
is retained for the pinned version-dependent snapshot branch.

File-based v2 CRLs now use Rustls chain, signature, issuer, revocation and expiry
verification; thisUpdate is checked separately because webpki omits it. verify-ca
omits only hostname checking, while verify-full retains it. Existing root files
also enable chain verification in prefer mode, following the pinned source.
Missing/unreadable/invalid-PEM CRL files do not activate revocation checking;
loaded malformed or unsupported DER fails explicitly. A certificate-only CRL file
requires a CRL and fails. This is not a claim of every OpenSSL CRL format/option:
v1/delta CRLs, CRL directories and system-root option behavior remain unqualified.

The rustls-webpki 0.103.17 patch permits the optional extensions field to be absent
in a v2 CRL, as libpq accepts. Signed bytes and verification algorithms are
unchanged. Registry archive/license audit: only src/crl/types.rs differs among
33 audited source/manifest/license files. The new direct x509-cert dependency was
already locked; no package version or C/C++ dependency was added.

All 9 paired version/snapshot controls and 16 paired CRL controls pass, including
failed probes, Redshift text mode, revoked/expired/future/bad-signature/wrong-issuer
and critical-extension rejection. Parallel12, cache13, unified-scan21, OAuth48
records (including the unchanged original on both engines) and debug8 pass.
The full original PG inventory remains 145 PASS / 7 SKIP / 0 FAIL; its separately
qualified OAuth prerequisite remains explicit. These are owned fixtures on PG17,
not live Redshift/Aurora or old-server acceptance.

Receipt: .context/artifacts/popular-extensions/postgres-transport-verification.json.
All 284 native/planner/AWS tests across 47 signed targets pass with TZ=UTC;
strict Clippy2 passes. All owned fixtures stopped; no heavy job remains active.
Next prioritize remaining AWS originals/providers using .context/aws-next-control.md,
then final core/platform/package/PyPI/Homebrew qualification. Remaining transport
notes are in .context/postgres-auth-settings-next.md. The full all-five goal stays
active; no new public release or Homebrew Core acceptance is claimed.

PostgreSQL OAuth/debug checkpoint, November 15, 2026:
All 26 pinned extension settings now have runtime registrations, including
pg_oauth_token and pg_debug_show_queries. This does not claim complete libpq-option
or provider compatibility. OAuth uses the source's session-token/PGOAUTHTOKEN
precedence and acquisition-scoped clearing. The Rust transport implements supplied-
token OAUTHBEARER, validated issuer discovery, same-endpoint reconnect, rejection,
require_auth policy and channel-binding refusal. It does not load libpq OAuth
plugins or implement their interactive device flows. Token handlers are redacted;
the captured token uses zeroizing storage.

Query debugging writes the source's double-newline records to stderr (despite the
upstream setting description saying stdout). It is process-global even for a
session SET. Simple/extended queries, COPY and internal type lookups are observed;
pool maintenance is suppressed. The per-client observer is inactive for unrelated
driver clients, and retained statement SQL is omitted from Debug.

The unchanged attach_oauth_token.test passes on C++ and Rust against the owned
loopback OAuth fixture; all 23 paired supplemental scenarios pass, including no
credential transmission on policy/issuer failures. Debug (8 records), RDS (11), pool (16), secret (30)
and unified-scan (21) controls pass. The complete original PostgreSQL
inventory remains 145 PASS / 7 SKIP / 0 FAIL (postgres-upstream-auth-all-1); the
separate OAuth original supplies one of those prerequisites without rewriting SQL.
The other six original skips remain explicit. This is local protocol/disposable-
server evidence, not live OAuth/AWS acceptance.

Receipt: .context/artifacts/popular-extensions/postgres-auth-verification.json.
All 279 native tests across 45 signed targets pass with TZ=UTC; strict
Clippy2 passes. All owned fixtures stopped. The driver audit checks the registry archive hash, ten changed files, one added
Rust OAuth module and unchanged MIT/Apache licenses. Earlier failed exploratory
receipts remain. Final-source full core, vendor/version/snapshot behavior,
remaining authentication/provider/platform/package checks and PyPI/Homebrew
publication remain open. Next source notes: .context/postgres-auth-settings-next.md.
The all-five goal remains active; no new public release.

PostgreSQL unified-scan checkpoint, November 15, 2026:
Standalone postgres_scan/postgres_scan_pushdown and postgres_query now use the same
scan data and executor as attached tables. Standalone binding reads catalog type
OIDs/page metadata (or the SQL-standard metadata path) and retains independent
read-only repeatable-read sessions. It never resolves ATTACH's default secret.
COPY, CTID tasks, snapshot sharing, worker timeouts, LIMIT/OFFSET pushdown, physical
DML preparation and mixed-scan optimizer grouping are shared. postgres_query keeps
its parameter rules, use_transaction=false behavior, no CTID splitting, and the
upstream lack of filter pushdown/cardinality/explain callbacks. Legacy pushdown is
controlled by the function name, independently of the attached-table setting.

Standalone sessions close directly on early termination rather than draining COPY
while issuing ROLLBACK. Partial page chunks are combined to the standard vector
size; ordinary full/query/materialized chunks use the direct path. View mutations
now request CTIDs and report the server's missing-column error like upstream,
instead of failing later on an artificial NULL rowid. Query trailing whitespace/
semicolon handling follows StringUtil::RTrim's platform C-char behavior.

Receipt: .context/artifacts/popular-extensions/postgres-unified-verification.json.
The complete 152-file original PG inventory remains 145 PASS / 7 SKIP / 0 FAIL
(postgres-upstream-unified-all-1), with original SQL unchanged. All 21 new paired
controls pass (postgres-unified-control-2), including executed COPY/filter/limit/
snapshot evidence, tight-pool mixed joins, query parameters, optimizer-off execution,
prepared reexecution, timeouts and view diagnostics. Early-close controls pass on
both engines against a deliberately slow tail (postgres-unified-early-2).
Final legacy 26, attachment 27, mutation 22, DDL 16, parallel 12, pool 16, codec 39,
cache 13, secret 30 and interruption 6 cohorts pass (*-final-1). All 279 native/
planner tests across 45 signed targets pass with TZ=UTC; strict Clippy 2 passes.
All owned fixtures stopped; no heavy job remains active. Failed exploratory view
fixtures remain in views-1/2; final controls assert the server diagnostic specifically.

Next: of 26 pinned settings, pg_debug_show_queries and pg_oauth_token remain
unimplemented. Source notes are in .context/postgres-auth-settings-next.md. Complete
those actual behaviors, vendor/version/snapshot/error-path audit, remaining auth
and skipped-prerequisite supplements, then provider/platform/package qualification
and PyPI/Homebrew delivery. Keep the original four mysql-scanner guards and other
skips explicit. The last full core run is frozen 66389563; its ART regression was
fixed by e6504e3a and the targeted original passes, but final-source full core is
still required. The all-five goal remains active/incomplete; no new public release.

PostgreSQL secrets/storage checkpoint, November 15, 2026:
Latest full original PG inventory: 145 PASS / 7 SKIP / 0 FAIL on Rust
(postgres-upstream-secrets-all-3), matching the C++ eligible-file count. The two
formerly failing secret files now pass unchanged on both engines. Four skips are
original mysql_scanner requirements; the other three require PGOAUTHTOKEN,
HAS_POSTGIS and AWS_RDS_DATABASE_AVAILABLE. Do not call the skips coverage.

The config provider accepts the pinned libpq option names/aliases, ordered alias
precedence, string conversion, redaction and ignored SCOPE behavior. ATTACH resolves
explicit/default secrets with ambiguity checks, preserves the original displayed
path, handles URI conflicts and applies attach-path overrides. Empty provider paths
are empty VARCHARs rather than NULL in duckdb_databases().

PostgreSQL secret storage probes before publishing ATTACH, creates a table only
when explicitly requested, preserves quoted/schema-qualified names, and reuses
registrations across detach/reattach. CRUD participates in the caller's transaction;
lookup uses scope/tie-break ordering and type-filtered SQL. The global manager lock
is released before remote I/O. Serialized-secret error text is redacted. Existing
DuckDB key/value serialization is reused; C++ writes/Rust reads and Rust writes/C++
reads both pass, including a write-back in the opposite engine.

RDS templates validate configuration without fetching credentials. Token generation
uses a separate connection/temporary secret/rollback lifecycle, existing Rust SigV4
signing, and the source's 840-second cache-age comparison. The signed token is used
as the PostgreSQL password on new pool connections. No-credential validation=none
returns the pinned unsigned URL. RDS name/password trimming follows the platform
C-char rule (including the observed non-ASCII suffix behavior), not Unicode trim.

Receipt: .context/artifacts/popular-extensions/postgres-secrets-verification.json.
All 30 paired secret controls pass (postgres-secret-control-3), including alias
collisions with 1..25 padding options, transactional rollback, storage conflicts,
scope/tie priority and URI handling. Both storage interop directions pass
(postgres-secret-interop-3). RDS controls validate SigV4 passwords and token reuse
across three connections per engine plus paired error diagnostics (postgres-rds-
control-3); this is an owned loopback protocol fixture, not live AWS validation.
The no-credential/provider SQL cohort passes both engines (postgres-rds-sql-control-3).
All 13 cache, 27 attachment, 22 mutation, 16 DDL, 12 parallel, 16 pool, 39 codec and
6 interruption regressions pass (postgres-secrets-*-1). All 284 native/planner/AWS
tests across 47 signed targets pass with TZ=UTC; strict Clippy 4 passes. Earlier
failed receipts remain. All owned fixtures stopped; no heavy job remains active.

PG fixtures now set SLT_FIXTURE_EXTENSION_DIRECTORY before either backend opens a
database. Pinned oracle artifacts are staged on the SSD, so original INSTALL
statements do not write extension binaries into the user's home. Ordinary corpus
defaults and original SQL remain unchanged.

Next: unify standalone postgres_scan[_pushdown] and postgres_query with attached
COPY/parallel/filter/limit/optimizer behavior (notes: .context/postgres-unified-scan-next.md).
Qualify remaining authentication/settings and skipped prerequisites, including the
AWS aws_secret_rds.test using an owned SSO fixture; its SQL only creates templates/
tokens, so no real RDS account is needed. Keep original wrong-require/mode-skip
files intact and use explicit supplements where appropriate. Finish remaining
provider/platform/package gates and PyPI/Homebrew delivery. The full core run of
66389563 had one ART export regression corrected in e6504e3a; targeted core secrets
and ART checks pass, but a full final-source core run is still required.
The all-five goal remains active/incomplete; no new release has been published.

Core refresh / legacy ART export correction, November 15, 2026:
The frozen 66389563 full run finished: 4,843 PASS / 33 SKIP / 21 FAIL. Its only
status change from the preceding full run was test_art_duckdb_versions.test.
Exporting the 0.9.1 fixture emitted `USING (` because the old checkpoint omitted
index_type_name. Pinned CheckpointReader::ReadIndex assigns ART before constructing
the index entry; the Rust reader now does the same. The unchanged original passes
(postgres-core-art-fixed-1.jsonl). CPP/Rust export reproduction is retained in
postgres-core-art-export-1; the full failed snapshot remains in
postgres-cache-conformance-1. The dashboard reflects latest per-file verdicts,
including the targeted correction; it is not a full run of the current working tree.
The passing baseline remains unchanged. Receipt: postgres-core-art-verification.json.
No heavy core job remains active. PostgreSQL secrets changes are uncommitted and
under test; inspect current live tools/processes before launching more heavy work.

PostgreSQL catalog/cache checkpoint, November 15, 2026:
The PostgreSQL full original suite now reports 143 PASS / 2 FAIL / 7 SKIP on Rust
(postgres-upstream-cache-all-2), versus 145 PASS / 7 SKIP on the C++ oracle. Nine
prior failures moved to PASS, with no other status changes. The remaining failures
are attach_secret.test and attach_secret_storage.test. No original SQL was edited.

Schema lookup retains the implicit main schema even when USE selects public.
CREATE-time composite/enum columns lose their outer alias while preserving JSON,
matching PostgresTableEntry. The first postgres_execute query sends BEGIN and SQL
in one Simple Query message. Disallowed use_transaction=false and query failures
use the upstream Invalid Error classification and statement context.

The information_schema mode now uses SQL-standard discovery queries, maps the
pinned data_type names, returns no discovered enums/composites/indexes, and preserves
CREATE-time layouts until cache reload. Seeded zero-column tables are omitted like
upstream. pg_staleness_query_enabled is registered FALSE by the pinned source,
despite its description; explicit NULL selects the inverse of information_schema
mode. The paired default-setting control verifies that behavior.

Table signatures contain identity/name/revision with the source separators, sampled
through a separate pooled Simple Query connection. Custom placeholders, NULLs,
column-count validation, ignored extra columns and multi-statement last-result
semantics are implemented. Signatures are staged per transaction and promoted only
on commit; a generation guard prevents promotion into a cleared/replaced cache.
Settings changes clear attached caches. Table/view invalidation preserves other sets.

A supplementary lock test found normal catalog discovery was preparing SELECT *
over the user table and blocking external DDL in an open transaction. Discovery
now resolves catalog OIDs/types directly. The previously failing case passes on
both engines. The Rust driver patch still changes only client.rs/query.rs across
33 source files from tokio-postgres 0.7.18; both licenses are unchanged.

Receipt: .context/artifacts/popular-extensions/postgres-cache-verification.json.
All 13 paired catalog controls pass (postgres-cache-control-2), including executed
SQL evidence for the standard metadata path, type reloads, custom signatures and
rollback/cache-clear behavior. Final 27 attachment, 22 mutation, 16 DDL, 12 parallel,
16 pool, 39 codec and 6 interruption regressions pass (*-2 directories). All 279
native/planner tests across 45 signed targets pass with TZ=UTC; strict Clippy 5
passes. Initial failing receipts remain. All owned PostgreSQL fixtures stopped.

Next: postgres/RDS secrets and PostgreSQL secret storage; unified legacy/query scans,
remaining authentication/settings and skipped-prerequisite supplements; final
provider/platform/package gates and PyPI/Homebrew delivery. A fresh full core run
will be launched from this checkpoint under postgres-cache-conformance-1; inspect
its controller log/receipt and live process before starting another heavy job.
Until that run completes, the last qualified full core remains frozen 83d8da21.
The all-five goal remains active/incomplete; no new release has been published.

PostgreSQL attached-scan checkpoint, November 15, 2026:
Attached tables now execute bounded COPY OUT scans with CTID page tasks, pooled
parallel workers and shared PostgreSQL snapshots for repeatable-read/serializable
transactions. READ COMMITTED omits snapshot sharing. Version <14, text mode and
nonpositive relpages disable splitting. Multiple scans reserve/materialize the main
connection according to the pinned optimizer rules; auxiliary leases return on
completion/drop. Worker statement/idle timeouts use real server settings.

LIMIT/OFFSET pushdown disables splitting. Supported comparison/IN/NULL/struct
filters are translated to PostgreSQL SQL, with upstream string collation and blob
literals. Optional join hints cannot become mandatory predicates. Ordinary rowid
reads yield NULL; a physical-planning callback enables CTIDs/materialization for
provider DML even with the optimizer disabled. Provider scans now retain their
cardinality callback rather than falling back to the native-table path. Query logs
register the structured PostgresQueryLog type and capture actual executed queries.

Receipt: .context/artifacts/popular-extensions/postgres-parallel-verification.json.
Latest Rust full 152: 134 PASS/11 FAIL/7 SKIP (postgres-upstream-parallel-all-2).
C++ reference: 145 PASS/7 SKIP (postgres-upstream-parallel-all-1). All originals stay
unchanged. The first scan discovery was 132/13/7; the final build fixes partitioned
EXPLAIN cardinality and filter pushdown with no other status changes. All 9 selected
scan/pool originals pass in the final Rust full run; C++ passed that cohort in
postgres-upstream-parallel-4. All 12 paired scan controls pass, including actual
worker/snapshot/timeout/filter log assertions, tight-pool joins and optimizer-off
mutations. All 27 attachment, 22 mutation and 6 API cancellation regressions pass.
All 272 native tests across 41 signed targets pass with TZ=UTC; strict Clippy run 2 passes.
CLI SHA starts f6f97a144265; SLT starts fb4484d7ed46. All owned fixtures stopped.

Initial control 1 used CLI shell log storage instead of memory and exposed an
unsupported optional join-filter hint. Control 2 corrected both; control 3 verifies
the final planner build. Failed receipts are retained. No new dependencies or gates.

Next: 11 original failures remain: main-schema resolution; created composite-type
field binding; postgres secrets and secret storage; four staleness/cache tests;
information_schema introspection; two transaction error-compatibility tests. Legacy
postgres_scan/postgres_scan_pushdown and postgres_query still need unified scan/
optimizer/logging/settings integration. Remaining authentication/prerequisites and
all provider/platform/package gates stay open. Full core is still frozen 83d8da21
and predates later PG work; final current-source core qualification is required.
No new PyPI/Homebrew release; the all-five goal remains active and incomplete.

PostgreSQL pool checkpoint, November 15, 2026:
Primary transaction connections now use a real per-catalog Rust pool. Leases return
at transaction completion, health-check sessions, clear prepared type-info caches,
roll back open/failed transactions and DISCARD ALL before reuse. Force/wait/try,
limits, timeout/interruption, lifetime/idle expiry, thread-local caching, thread-exit
return and background reaping are implemented. postgres_configure_pool exposes live
configuration and counters; pg_pool_* settings initialize future pools, while the
deprecated connection limit/cache callbacks update attached pools as upstream does.

The first lifecycle probe caught ROLLBACK and DISCARD ALL sharing a query message;
Postgres rejects that. They are separate now, with ReadyForQuery status tracking
and Sync when needed, so idle sessions are not sent spurious ROLLBACKs. The driver
patch still changes only client.rs/query.rs from tokio-postgres0.7.18; licenses and
dependency versions stay unchanged (postgres-pool-driver-audit.json). Pinned pool
source0a8505f775dae7bb30edd37f848d5975bf72884e and verified Git blob hashes are in
postgres-pool-source. No C/C++ product code or default-off feature gates were added.

Final receipt: .context/artifacts/popular-extensions/postgres-pool-verification.json.
28 real-server backend checks pass (postgres-pool-backend-4), including PID reuse,
DISCARD cleanup, prepared-type cache reset, contention/timeout/cancellation,
expiry/reaper/TLS cache and failed transaction recovery; zero spurious rollback
warnings. All16 paired SQL controls pass (postgres-pool-control-3). Five unchanged
originals pass both engines (postgres-upstream-pool-4): pool options/configure,
autoload, multi_join and concurrent_queries. The source slow-pool/early-release
files still need the missing parallel scan/settings implementation; they are not
claimed from these results. Earlier27 attachment/22 mutation/16 DDL/39 codec SQL
cohorts pass (postgres-pool-*-regression-2), plus all6 API cancellation modes
(postgres-pool-interrupt-2). All272 native/runner tests across41 signed targets and
strict Clippy5 pass. CLI SHA startsadb1811df77e; SLT startsfdcf0e446b84. All owned
fixtures stopped and no jobs remain active. Initial failed receipts are retained.

SLT_FIXTURE_SECRET_DIRECTORY now sets an owned existing absolute credential
storage directory in either backend's startup configuration. The original SQL stays
unchanged. PG upstream/CLI/codec/interruption harnesses isolate secret storage before
authentication, preserving ordinary corpus defaults when the override is absent.

Next: implement pg_pages_per_task/CTID/parallel scan integration and pushdowns,
remaining settings/logging, full cache staleness/rebinding, secrets/RDS/authentication
and missing prerequisites. Verify platform-specific hardware-derived pool defaults
in the platform qualification. The full152 discovery remains postgres-upstream-all-1,
not current acceptance. The last full core run is frozen83d8da21 and predates later
milestones. Complete final core, remaining extension/provider/platform/package gates,
then PyPI/Homebrew delivery. The all-five goal remains active/incomplete; no release.

PostgreSQL binary-file checkpoint, November 15, 2026:
Normal builds now provide COPY TO/FROM (FORMAT postgres_binary) and
read_postgres_binary(path, columns=..., buffer_size=...). The Rust implementation
uses the pinned 19-byte header/row/footer framing, bounded refill behavior,
caller-supplied types, decimal scale digits, array/composite OIDs, NULL replacement,
GEOMETRY/EWKB and scalar/temporal encodings. It routes file I/O through existing
filesystem hooks, handles file URLs/home paths, and enforces external-access rules.
Prepared scans get fresh cursors; EOF is fused. Bounds/column-count checks fail
before decoding malformed layouts.

The original binary-to-real-PostgreSQL round trip exposed the old checked timestamp
epoch conversion; the pinned reader uses wrapping arithmetic. Decoder/writer epoch
handling now matches it, and date writes enforce the pinned range/message. The
pg_null_byte_replacement setter now returns the oracle's Binder error for NUL in
the replacement. No new dependencies, C/C++ product code or feature gates.

Final receipt: .context/artifacts/popular-extensions/postgres-binary-verification.json.
All7 unchanged binary originals plus attach_types_date/timestamp pass on both
engines (postgres-upstream-binary-3). All60 controls pass (postgres-binary-control-4):
11 raw-byte writer comparisons, both read directions, nested values/geometry,
header/buffer/EOF boundaries, malformed-file diagnostics, prepared scans, NULL and
numeric-NaN settings. All4 I/O controls pass (postgres-binary-io-1), including actual
GETs from an owned HTTP server, home paths and disabled reads/writes with no output.
The HTTP fixture isolates secret storage/proxy configuration and is stopped.
All27 attachment,22 mutation,16 DDL/export and39 codec SQL regression cases pass
(postgres-binary-*-regression-1). All219 native tests across39 signed targets pass
with TZ=UTC (postgres-binary-unit-results.json), and strict Clippy5 passes. CLI SHA
starts b21c4235070b; SLT starts d5117bd92e79. All owned fixtures stopped; no jobs live.
Initial failed receipts remain, including invalid control SQL/CRS/URL setup and the
real timestamp, file-URL and setter-error mismatches corrected by later runs.

Next PG work: connection pooling/session reuse; remaining settings/filter/limit/
parallel scans; staleness/rebinding; secrets/RDS/logging/authentication; remaining
original files and prerequisites. Isolate DuckDB persistent-secret directories in
the upstream PG fixture before default-secret authentication is enabled. The full152
inventory discovery is postgres-upstream-all-1, not a current full-suite pass.
The last full core run is frozen83d8da21 (4,844 PASS/33 SKIP/same20 FAIL, no regression);
it predates the DDL and binary milestones. Final current-source conformance, remaining
extension/provider/platform/package gates and PyPI/Homebrew delivery remain open.
The all-five goal is active and incomplete; no new release has been made.

PostgreSQL DDL/export/hstore checkpoint, November 15, 2026:
The working implementation now creates and lists server-owned indexes, handles
CREATE INDEX IF NOT EXISTS, creates/replaces/drops views, and sends CHECKPOINT on
the active PG transaction connection. Remote DDL quotes identifiers as the pinned
source does. Catalog lookup distinguishes exact-case objects; CREATE/DROP preserve
unrelated cached definitions. Schema table/type/index name sets are captured
together. Created tables retain aliases/defaults without changing decoder layouts,
including JSON and arrays while pg_array_as_varchar=true. Full staleness handling
and pooling remain pending.

COPY FROM DATABASE and EXPORT enumerate providers, propagate I/O errors and clean
up temporary metadata transactions on failure. COPY keeps resolved type infos
instead of converting them to self-referencing SQL aliases. EXPORT preserves the
pinned existing-composite-type import limitation; a schema-filtered round trip of
newly created tables/views passes. Mixed-case index-expression failure is also
preserved from C++. Hstore get/to_json use the pinned byte parser, NULL and duplicate
key behavior, JSON escaping and error positions. No new dependencies or gates.

Final evidence in .context/artifacts/popular-extensions/postgres-ddl-verification.json:
16 paired DDL/export controls (postgres-ddl-control-8); hstore 200 inputs x17 keys
plus NULL/control bytes and9 malformed-input cases (postgres-hstore-control-3);
9 unchanged originals pass both (postgres-upstream-ddl-3); all earlier27 attachment,
22 mutation,7 metadata and39 codec SQL controls pass (postgres-ddl-*-regression-2).
All40 targeted native copy/export/index/catalog files pass (postgres-ddl-core-targeted-2).
All216 native tests across39 signed targets pass with TZ=UTC (postgres-ddl-unit-results-2.json),
and strict all-target Clippy6 passes. All owned servers stopped. CLI SHA starts
3cd99b40f72c; SLT starts b31ade7ecd6b. Failed discovery/control receipts remain.
No active jobs remain at this checkpoint. Staged source copies in postgres-ddl-stage
are obsolete; do not reapply them.

The full core run at frozen83d8da21 completed with 4,844 PASS /33 SKIP /same20 FAIL,
zero status changes/regressions and unchanged passing baseline. Its verification
is postgres-metadata-conformance-verification.json; release SLT SHA starts9d162655.
That full run predates this DDL milestone; final current-source conformance and
platform/package gates still remain. No release was made.

Next PG work: binary file COPY/read functions, connection pooling/session reuse,
remaining settings/filter/limit/parallel scans, staleness/rebinding, secrets/RDS,
logging/authentication and remaining originals. The full152 discovery is recorded
in postgres-upstream-all-1; do not turn passing subsets or skipped prerequisites
into full acceptance. Finish remaining AWS/HTTPFS/ICU/provider/platform gates,
then PyPI/Homebrew delivery. The all-five goal remains active and incomplete.

PostgreSQL full-inventory discovery and metadata checkpoint, November 15, 2026:
The frozen first all-152 run completed: C++ 144 PASS / 7 SKIP / 1 FAIL;
Rust 95 PASS / 7 SKIP / 48 FAIL / 2 CRASH. The C++ failure is the original binary
COPY test needing server-file permissions; the owned fixture now grants that role
only for this original and revokes it in finally. The unchanged C++ rerun passes
(postgres-binary-fixture-oracle-1), and its server stopped. Four skips
require mysql_scanner in the original PG files; OAuth, RDS and PostGIS prerequisites
are also absent. Source mode-skip directives remain untouched, so file PASS does
not qualify skipped suffixes. Receipt: postgres-upstream-all-1, including crash reports.

Working source adds fallible internal catalog enumeration for remote schemas,
tables and types, correct database type/internal schema metadata, deduplicated
column names, case-insensitive type lookup and CREATE-time default expressions.
The optimizer now gates extracted-field scan capability on native storage: remote
table identity had incorrectly enabled it and caused both composite-field crashes.
All seven paired metadata controls and all nine selected unchanged originals pass
on both engines, including both formerly crashing files. Receipts:
postgres-metadata-control-1 and postgres-upstream-metadata-1. Owned servers stopped.
All 26 signed runtime library tests and strict catalog/optimizer/runtime all-target
Clippy pass (postgres-metadata-unit.{log,json}, postgres-metadata-clippy-1.log).
Fresh full core conformance is the next running gate.

This is not full PostgreSQL acceptance: index/view creation and metadata, cache
staleness/rebinding, pooling, secrets/RDS/authentication/options, binary files,
hstore, scan pushdown and the remaining original failures still need work. Remaining
five-extension/platform/package/publication gates stay open; no new release.

PostgreSQL mutation checkpoint, November 15, 2026:
working source now implements UPDATE, DELETE, MERGE and ON CONFLICT through remote
mutation state. MERGE materializes input before interleaved action sinks; delete
CTID batches and temporary-table updates follow the pinned algorithms. PK/UNIQUE
metadata maps actual PostgreSQL attnums, including dropped-column gaps. The four
supported remote ALTER operations now dispatch directly; ADD COLUMN resolves its
type first, and missing DROP IF EXISTS resolves the catalog default schema.

All 22 paired mutation/ALTER controls pass (postgres-mutation-control-4). Nine
unchanged upstream files pass on both engines, including the million-row deletion
(postgres-upstream-mutation-2). The later mode-skip in attach_delete stays intact:
its passing result covers the executed prefix, not the skipped suffix. Combined
with the prior cohort, 24 original files have passing Rust/C++ receipts. All six
API cancellation modes pass and leave rows/transaction state unchanged as expected
(postgres-mutation-interrupt-1). Strict final Clippy 9 passes, as do all 216 native tests across 39 signed targets
with TZ=UTC (postgres-mutation-unit-results.json). All owned servers stopped.

The all-five goal is still incomplete: catalog listings/staleness/rebinding,
pooling/session retention, secrets/RDS, remaining settings/authentication/DDL and
the complete 152-file PG suite remain, followed by remaining extension, full core,
platform/package and publication gates. No release made.

PostgreSQL real-attachment checkpoint, November 15, 2026:
working source now uses a real remote catalog and transaction-owned sessions for
ATTACH, reads, query/execute, CREATE/DROP and INSERT/CTAS via COPY. It buffers through
the existing spillable column storage, including materializing a replacing CTAS
before dropping its source. This is partial implementation: UPDATE/DELETE/MERGE,
remaining DDL/metadata/cache/pool/settings/secrets/auth and the full suite remain.

All 27 paired attachment controls pass (postgres-attach-control-5), all 39 value/type
cases now pass through actual Rust SQL (postgres-codec-runtime-2), and 15 unchanged
originals pass on both engines (postgres-upstream-attach-2). Three API cancellation
modes pass, including COPY rollback and no lingering remote transaction
(postgres-interrupt-control-2). Strict Clippy10 passes. All 216 unit/integration tests across 39 signed targets
pass with TZ=UTC (postgres-attach-unit-utc-results.json). One existing persistence
test assumes UTC rendering; its local-timezone failure is retained in the first run. Receipts are under `.context/artifacts/popular-extensions/`.

A small Rust-only tokio-postgres 0.7.18 patch provides raw text-format rows; only two
upstream source files differ and licenses remain. SQL parameters now use the pinned
mixed-format/width rules, separately from COPY. No package version changes. Direct
native-transaction handles replace weak planner-context reliance in PG execution.
Projection and CTAS ordering failures were corrected; raw failed receipts remain.

The frozen d8f61a2f core run finished: 4,844 PASS / 33 SKIP / same 20 documented FAIL,
zero regressions or status changes, passing baseline unchanged. Evidence is
postgres-hooks-conformance-verification.json; release SLT SHA starts 5c5b59f55bbe.
This full run predates the new attachment changes. Fresh final integration,
platform/package gates and PyPI/Homebrew publication remain. Goal active, incomplete.

Remote-catalog engine hooks checkpoint, November 15, 2026:
internal Rust CatalogBackend/TableBackend traits now provide fallible metadata
lookup, catalog-specific default schemas and provider scans on real table entries.
The optimizer and executor distinguish native storage capabilities from table
identity. USE/search-path lookup honors the backend default while preserving native
main-schema fallback. Transaction-owned participants are reused per catalog,
finished outside the native manager lock, and cleaned up on failure or drop.

All 26 signed runtime unit tests and strict storage/catalog/planner/optimizer/
execution/runtime Clippy pass. This includes synthetic provider scans through the
real binder/optimizer/executor, provider-error propagation, native search-path
fallback, participant reuse/order and failed-commit/drop cleanup. Receipts:
postgres-catalog-hooks-tests-2.{log,json} and postgres-catalog-hooks-clippy-6.log
under `.context/artifacts/popular-extensions/`. The first hook test caught USE still
selecting main and is retained in postgres-catalog-hooks-tests-1.log; corrected
source passes. Full scripts/conformance.sh qualification is the next gate.

These are engine hooks, not completed PostgreSQL ATTACH support. The actual remote
catalog/storage owner, PG session leases, DDL/DML sinks, query/execute, pooling,
remaining settings/authentication and full original suite remain required. The
all-five goal and publication gates remain active and incomplete.

PostgreSQL codec and legacy SQL checkpoint, November 15, 2026:
normal builds now register bundled LOAD postgres, postgres_scan,
postgres_scan_pushdown and postgres_attach. The legacy attach creates views,
matching upstream; SQL ATTACH's remote catalog/transactions/writes remain pending,
as do actual filter pushdown, pooling, remaining authentication/options and the
full 152-file suite. Fresh integration conformance and package/platform gates
remain. No new public release; the all-five goal remains active.

Seven unchanged scanner originals pass on both engines, including the exhaustive
slow decimal test (postgres-upstream-scanner-1). Thirty-nine value/type comparisons
pass: 13 actual SQL scans and 26 backend table/query-mapping cases
(postgres-codec-control-4). Twenty-five paired SQL controls and the Rust API/server
cancellation control pass (postgres-scan-control-2). Four malformed-codec tests,
the updated TLS/SCRAM/wire/COPY probe and strict backend/runtime Clippy pass
(postgres-codec-unit-tests.log, postgres-wire-control-3, postgres-scan-clippy-4.log).
All 23 signed runtime library unit tests also pass (postgres-runtime-unit-tests.log).
Owned PostgreSQL servers are stopped. Receipts are under
`.context/artifacts/popular-extensions/`; the extension spec records exact scope.

Pinned legacy quirks are preserved: direct scan/attach does not inspect
`enable_external_access`, and legacy scans keep numeric NaN-as-NULL even after
`pg_numeric_nan_as_null=false`. SQL ATTACH has separate access checks to implement.
The backend now preserves EOF on repeated row/COPY reads and sends real PostgreSQL
cancellation requests while blocked. No locked package version changed.

Core conformance and PostgreSQL backend checkpoint, November 15, 2026:
`scripts/conformance.sh` completed on code9b1627fe: 4,897 files, 4,844 PASS,
33 SKIP and the same20 documented FAIL files; zero ratchet regressions. All43
status changes from the prior full run are SKIP→PASS. The passing baseline is
unchanged. Evidence: azure-full-conformance-1.log and
azure-full-conformance-verification.json under `.context/artifacts/popular-extensions/`.

A new Rust PostgreSQL wire backend now provides streaming binary rows/COPY,
parameter bytes and type modifiers, owned Tokio runtimes, cancellation and TLS.
The signed wire probe passes actual TLS/non-superuser checks, binary round trips,
rollback, cancellation, nested-runtime use/teardown, SSL-mode checks, wrong-host
and wrong-password controls against PostgreSQL17.11. Reference TLS control passes;
servers stop cleanly. Strict backend Clippy passes. Dependency audit adds41 Rust
packages and preserves every previously locked version; no new native library
package is added. See postgres-wire-control-2, postgres-dependency-audit.json and
postgres-backend-clippy-final-2.log.

The restored-database fixture passes4 unchanged original files on C++ in
postgres-upstream-fixture-2. This is oracle fixture qualification only. PostgreSQL
SQL registration, catalog/transaction/mutation integration and the152-file Rust
cohort are still pending; LOAD postgres is not yet implemented. OAuth/CRL and other
libpq option parity remain. The all-five goal also still includes remaining AWS
web identity/RDS, other extension/platform/package gates and publication. No new
public release was made. Older checkpoints below retain their original scope.

Azure original-SQL milestone, November 15, 2026: all27 unchanged original files
now PASS on both C++1.5.6 and Rust, with zero skips, fixture errors or invalid
authorizations. Receipts: `.context/artifacts/popular-extensions/azure-upstream-all-2/`.
This includes identity, both large/concurrent-write suites, all4 proxy tests and real
persistent-secret data integrity. Fourteen transfer controls per engine also pass
on the final development image (azure-transfer-control-final). Signed core unit
checks pass37 function and31 Parquet tests, with2 existing ignored Snappy tools;
strict function/HTTPFS/Parquet/runtime/SLT Clippy passes (azure-core-tests-final,
azure-core-clippy-final.log).

Core corrections enable nonlocal Parquet prefetch and separately validate scan
handles, with an internal direct-read hook to avoid duplicate provider read-ahead.
Azure follows upstream's Last-Modified cache validation; ETags guard download chunks.
Configured read buffers/chunks/concurrency and ADLS Blob-vs-DFS routing are honored.
No cache budget or local-file default changed. The earlier profiling failure was
resolved, not accepted as a divergence; fresh Azurite objects fall within the pinned
ten-second timestamp cache guard, while the final fixture uses source-file times.
The fixture implements100-continue and concurrent TLS handshakes, validates auth,
and keeps test SQL/data unchanged. See extensions/azure/SPEC.md for exact history.

The all-five goal is still incomplete. Full core conformance/release qualification
is the next gate, followed by remaining AWS web identity/RDS, PostgreSQL, other
extension/provider/platform gates and publication. No new public release made.

Azure identity checkpoint, November 15, 2026: Rust now acquires environment,
workload, CLI, managed-identity and service-principal/certificate tokens. Twenty-five
paired identity controls pass on the final signed development image, with matching
provider request traces and CLI arguments/environment. Certificates are independently
verified (RSA signatures and claims), and all client/object/resource selectors are
covered. The pinned Unix CLI PATH-only environment, valid token JSON on nonzero exit,
13-second timeout, legacy timestamp rules and direct-managed transport behavior are
preserved. Native CLI and Rust API interruption checks stop helper descendants; the
API returns ErrorKind::Interrupt. Nine unchanged Blob/VFS originals and 12 ADLS
protocol controls per engine remain passing. Strict HTTPFS/runtime/SLT Clippy passes.
Receipts: azure-identity-control-4, azure-interrupt-{api,cli}-final,
azure-identity-blob-regression-1, azure-identity-dfs-regression-1 and
azure-identity-clippy-final-2.log under `.context/artifacts/popular-extensions/`.
The full goal remains incomplete: unchanged cloud originals, advanced option/
refresh/challenge/network-cancellation behavior, platform qualification, AWS web
identity/RDS, PostgreSQL, full conformance and publication remain. Azure Arc's macOS
rejection matches; Linux/Windows Arc success is unverified. No public release made.

Azure ADLS checkpoint, November 15, 2026: Azure now registers both Blob and
ADLS (`abfss://` and `abfs://`) Rust filesystems. SharedKey-authenticated protocol
fixtures pass 12 SQL controls per engine, including directory traversal, paginated
listing, append/flush, close=true, and partitioned Parquet. The fixture's independent
C++ qualification also passes. Nine unchanged Blob/VFS originals pass on both
engines; strict function/HTTPFS/runtime/SLT Clippy passes. Receipts under
`.context/artifacts/popular-extensions/`: azure-dfs-control-1,
azure-dfs-oracle-2, azure-dfs-blob-regression-1, azure-dfs-clippy-final.log.
This adds protocol-fixture acceptance, not live Azure or full extension acceptance.
Identity providers, remaining originals/options/cancellation, AWS web identity/RDS,
PostgreSQL, full conformance and publication remain. The all-five goal is active.

Azure Blob checkpoint, November 15, 2026: the all-five goal remains active and
incomplete. Normal builds now register bundled Azure loading, all secret-provider
metadata and a Rust Blob filesystem with SharedKey/SAS auth, range reads, listing,
block uploads, commits and logging/redaction. Eight unchanged Azure originals pass
on both engines, including the large/concurrent write test. Twelve paired auth/name/
metadata controls pass. The original azure.test profile expectation fails on both
engines with different actual request counts; raw results are retained unchanged.
The signed final development image also passes the existing AWS signed-network/
process-refresh control (4 cases, 17 requests, 0 invalid signatures). Strict
all-target function/HTTPFS/runtime/SLT Clippy passes. Receipts live under
`.context/artifacts/popular-extensions/azure-upstream-blob-3/`,
`azure-blob-control-2/`, `aws-after-azure-control-1/`, and `azure-clippy-final.log`.
See extensions/azure/SPEC.md and scripts/azure-tests/README.md for exact scope.
Azure token acquisition, ADLS, full option/cancellation semantics, remaining Azure
and AWS originals, PostgreSQL, full conformance and package/publication gates are
still required. Identity SDK1.13.2 source references are saved with hashes in
`azure-sdk-reference/`. No new native dependencies, no C++ bridge and no release.

AWS local-original checkpoint, November 15, 2026: 18/21 unchanged originals now
pass on both engines: eleven metadata/profile, three signed S3, two environment,
and two proxy files. The independent loopback fixtures validate S3 signatures,
malformed-region/invalid-key rejection and authenticated proxy traffic. Fresh
storage is used for each engine. The refresh original retains an identical raw
failure on both engines: unchanged credentials produce no refresh log in pinned
HTTPFS; the separate rotating-process control passes actual refresh and logging.
Final environment fixture records identical local 403 HEAD/GET traffic. RDS and
web-identity originals remain, along with Azure, PostgreSQL, full conformance and
package/release gates. The all-five goal is active and incomplete. Receipts:
`.context/artifacts/popular-extensions/aws-upstream-data-1/`,
`aws-upstream-proxy-1/`, `aws-upstream-env-4/`; see extensions/aws/SPEC.md.
Runner strict Clippy and Python syntax checks pass. No release made.

AWS integration checkpoint, November 15, 2026: the active all-five goal remains
incomplete. AWS now has normal LOAD/INSTALL, credential_chain secret binding,
legacy load_aws_credentials, type/provider autoload and query cancellation. Current
paired controls pass 31/31 against official C++1.5.6. Independent S3 signature and
credential-rotation controls pass on both engines (17 requests, no invalid signatures).
The public Rust API interruption probe returns ErrorKind::Interrupt and both CLI/API
checks stop helper descendants. The RDS backend signer matches a captured C++ token
byte-for-byte at its recorded timestamp; RDS SQL integration is still pending.
Eleven unchanged AWS metadata/profile originals pass on both engines with httplib
explicitly selected; default-client runs retain the original HTTP-message skip.
No test SQL or expected result was edited. See extensions/aws/SPEC.md and
`.context/artifacts/popular-extensions/` (aws-sql-current-31, aws-network-control-final,
aws-interrupt-api-1, aws-interrupt-cli-2, aws-rds-tests-*, and
aws-upstream-metadata-httplib-3). These are development checks, not release-image
qualification. Full AWS data-plane/IRSA/RDS/proxy originals, Azure, PostgreSQL,
full conformance and package/publication gates remain mandatory. No release made.

Local service fixtures, November 14, 2026: the owner authorized emulated AWS/Azure
and disposable local PostgreSQL integration instead of supplying cloud accounts.
`scripts/local-services/README.md` documents the repeatable setup and runner.
Moto 5.2.5, Azurite 3.37.0 and PostgreSQL 17.11 pass eight grouped checks, including
Rust HTTPFS S3 read/COPY and C++1.5.6 S3/Blob/PostgreSQL controls. All services were
stopped after verification. Tools, data and receipts are on the external SSD at
`.context/artifacts/local-services/`; final evidence is `check-final/verification.json`.
AWS credential-chain, Azure and PostgreSQL Rust implementations remain pending.
Azurite does not emulate ADLS Gen2: add separate ADLS protocol fixtures. IAM/Entra,
real cloud policies and cloud-only behavior remain unverified, not blockers for
independent implementation/local integration. Do not ask again for cloud accounts
as a prerequisite to this work. These test tools are not engine dependencies.

Active five-extension work, November 14, 2026: the user authorized HTTPFS, AWS,
Azure, ICU and PostgreSQL compatible implementations against DuckDB 1.5.6. This
work is **incomplete**. Docs-first commit `6793bbd8` pins the source contracts;
`extensions/*/upstream.json` inventories 395 original SQL files across the five.
HTTPFS now has bundled offline INSTALL/LOAD, aliases and an internal filesystem
autoload bridge that preserves explicit settings and access restrictions. The
signed final CLI passes 10 transport/developer cases (8 Rust, 2 C++ controls).
Strict all-target Clippy passes for function/runtime/capi. A canonical 67-file
ICU/extension run via scripts/conformance.sh passes its unchanged ratchet:
Rust 65 PASS / 2 prerequisite SKIP; C++ 63 PASS / 4 prerequisite SKIP. Both skip
two LOCAL_EXTENSION_REPO cases; the C++ shim additionally lacks TPCH for two
mixed-feature tests. This is a targeted run, not a new full-corpus qualification.
The first runtime-unit checkpoint passed 23 tests before the autoload bridge;
the bridge is covered by the final transport/cohort tests. Receipts are under
`.context/artifacts/popular-extensions/`, especially `bundled-final/`,
`conformance-final/`, and `httpfs-clippy.log`. Earlier failing smoke/path-layout
runs are retained. No baseline or original tests were weakened.
AWS, Azure and PostgreSQL remain **unimplemented**; do not count inventories as
support or end the requested work at HTTPFS. PostgreSQL's disposable local-server
oracle control passes five checks against C++1.5.6/PG17.11 and stops its server;
Rust was not tested. AWS SDK ordering and Azure's additional managed_identity/
abfs surfaces are recorded in the specs. Next: implement credential providers,
Azure filesystem and PostgreSQL remote catalog/transaction integration, then run
all pinned suites and actual service/package acceptance. No new public release
was made. The published post3 below predates these HTTPFS loading changes.

Current publication, November 14, 2026: roastedDuck `1.5.6.post3` is public on
GitHub and PyPI, with a Homebrew tap and verified native bottles. The release tag
points to `afe4e2bb2baf79addf027b35b1ede98c2e05ad4f`; main contains the merged source,
and `v1.5-variegata` was advanced without rewriting history. All 15 ordinary PyPI
index installs pass, and public Homebrew bottle installs/tests pass on macOS ARM64
and Linux x86_64/ARM64. See [the release record](release-post3-20261114.md) for exact
runs, source/artifact scope, and retained exceptions. FTS/VSS are bundled; HNSW
remains in-memory only. No physical-device or notarization acceptance is implied.
Earlier checkpoints below retain their historical scope.

Extension developer experience, November 14, 2026: FTS/VSS stay in the monorepo,
with inventory manifests, runnable SQL examples, and a [loading guide](../website/docs/extensions.md).
Bare INSTALL/FORCE INSTALL now acknowledge the bundled implementations offline;
repository/version overrides produce engine-upgrade guidance. LOAD is the normal
startup path. Explicit FTS startup before pragma batches and VSS's pinned
non-autoloadable status are documented. The signed runtime cohort passes 22 tests,
14 developer journeys pass without downloaded extension binaries, and the strict
documentation build passes. Receipts: `.context/artifacts/extension-dx-build-2/`,
`extension-dx-5/`, and `extension-docs/`. Earlier failed smoke attempts are retained;
the final smoke follows the documented startup sequence and pinned allowlist.
Full conformance after installer commit `3def127d` passes: 4,801 PASS / 76 SKIP /
20 documented FAIL, zero regressions, and no status or failure-classification
changes across 4,897 files. See `.context/artifacts/extension-dx-conformance-1/`.
The developer smoke is also wired into native candidate qualification CI; that
hosted run is not claimed by these local receipts. No new repositories or public
release artifacts have been created.

Current extension work, November 14, 2026: roastedDuck's compatible FTS and VSS
implementations are linked in normal builds. FTS's all-stemmer byte differential,
upstream SQL/directive controls, and bidirectional database checks pass; see
[the FTS spec](fts-extension-spec.md#verified-fts-milestone-2026-11-14).
The corrected VSS candidate passes 12 unchanged in-scope original files and five
memory supplements. Five genuine persistence originals retain raw failures under
the in-memory-only scope. The full recall matrix passes all 405 Rust ef200 cells:
324,000 adjudicated measurements, zero failures, lowest cell mean 0.9741 against
the unchanged 0.95 requirement. Core (12), storage (110), and runtime (21) signed tests,
strict lint, workspace checking, normal INSTALL/LOAD, FTS interoperability, and
opaque C++ HNSW-file checks pass. Exact source/binary identities and prior failed
runs are retained in [the VSS spec](vss-extension-spec.md). Final full conformance
on code commit `07908b18` passes with 4,801 PASS / 76 SKIP / 20 documented FAIL
across 4,897 files and zero ratchet regressions. All prior 4,880 file statuses and
skip reasons are unchanged; the five added failures are the scoped persistence
cases. The two directive-corrected FTS controls pass on the final runner. The
existing core ratchet remains unchanged. This completes the declared local source
milestone; the historical release dispositions below do not publish or qualify
these additions on other platforms.

Current disposition, November 6, 2026: the owner explicitly approved a physical-device test exception. The goal is complete under that scope: all 22 scoped software collection/review requirements are evidenced; actual iPhone/iPad execution and provisioning remain **unverified, excepted by the owner**. Device builds, signatures and simulator tests retain their verified status. The [delivery index](release-candidate-index-20261106.md) links the new signed disposition, unchanged archive and all known limitations. Older dated statuses below are historical.

The exact Mac2556 and Linux2663 engine images have completed the recorded SQL, shell, C API/ADBC, Python, Go, Swift, storage and codec checks. All 15 normal Python wheels are qualified. Final relocation/runtime audit2921 passed, and the signed candidate archive2924 extracted with all 300 payload files and symlink targets unchanged. Known SQL failures, matching skips, reference crashes and shell differences remain explicit; this is scoped verification, not a universal no-exception claim.

The unchanged aggregate performance policy is met: best-time geometric means are 7.2–15.6% longer, with 62.2–78.1% less interpreter-adjusted geometric-mean RSS. ClickBench summed times remain 22–25% longer, and its largest one-thread peak is almost C++'s. The [current performance report](performance-final-native-20261106.md) retains all 63 flagged configurations, four COPY profiles, five whole-file stress outliers and every raw sample. No cache or memory budget was increased.

The live worktree matches 2,439 of the frozen snapshot's 2,446 inputs byte for byte. The seven differences are status Markdown files; no Rust, Cargo, runtime, test or fixture inputs differ, and no additional source files were found. The tested snapshot and raw records remain unchanged.

Historical verification as of November 4, 2026 uses frozen source 2253, signed Mac artifacts 2268 and signed Linux artifacts 2255. The Mac SQL review covers all 4,870 original files: Rust has 4,826 passes, 30 skips and 14 documented raw failures; the unchanged C++ reference has 4,839 passes, 30 skips and one retained reference failure. All 75 nonpasses were reviewed with no unexplained results or skip differences. The 57 individual file-time outliers remain available for coupled measurements.

Mac focused controls and all CAST/TRY_CAST queries match. The public C API, native ADBC, complete Go and Swift suites, and four typed Go persistence/WAL journeys passed. All 149 workspace harnesses compiled fresh, were signed before execution, and produced 1,085 passes, zero failures and seven unchanged ignores. All five normal Mac Python ABI cells, 3.10 through 3.14, passed independent review: 31,135 matching XML outcomes per engine, comprising 30,743 passes and 392 retained nonpasses. The evidence also covers 36 typed WAL journeys, 216 encryption cases, 18 installed ADBC environments, 40 typing runs and 108 client workload samples. Individual speed/RSS outliers remain explicit; these results do not grant native benchmark or release acceptance.

All three signed Apple ARM64 SDK slices and the full iOS simulator checks have passed their scoped reviews. Both Linux architectures completed the 4,870-file Rust corpus with 4,828 passes, 28 skips and 14 reviewed raw failures each. The shell review then found 531 GNU diagnostic mismatches: C++ emits `Invalid Error: stoull`, while Rust added conversion details. The fix is frozen as source2418; both strict release builds and signature gates passed. The full corrected arm64 shell collection and independent review passed: 21,460 byte cases and all 399 native filename obligations are covered, with documented reference/stack differences retained. All 531 original GNU diagnostic cases now match C++ on both current Linux targets, with exact per-platform stdout, stderr, exit and file comparisons. Both Linux full shell collections and independent reviews have passed, with all original inputs and documented differences retained. The original HTTP logging test also passed on C++ and Rust for both architectures after installing the authenticated offline prerequisite; the original full-suite skips remain unchanged. Both Linux public C API suites passed all 30 harnesses and 155 cases per engine, with independent raw-log and library-loader review. Both Linux ADBC suites also passed all 64 cases and 3,040 assertions per engine, with independent runtime-image, default-restore and public-consumer checks. Go and Swift suites and their independent typed persistence/WAL consumers passed on both Linux targets. A Python-3.10-incompatible evidence hash caused a post-success Swift export failure; completed arm64 controls were recovered byte-for-byte without replay, and x86_64 consumers ran with a streaming hash fix. Independent Go/Swift reviews passed. All five normal Linux arm64 Python 3.10–3.14 cells passed independent review: 30,743 passes and 392 matching nonpasses per engine, plus 36 typed persistence journeys, 216 secure encryption cases, packaging, typing and installed ADBC. All ten Linux normal Python cells (CPython3.10–3.14 on arm64/x86_64) passed independent review:62270 matching XML outcomes per engine (61486 PASS/784 retained nonpasses),72 typed persistence/WAL journeys,432 encryption cases,36 installed public ADBC environments and80 typing runs. All36 client workloads and216 samples remain individual, separate from native macro acceptance. The final HTTP readiness race was corrected with atomic publication and deterministic red/green testing; completed C++ and nine-cell cohorts were reused without replay. Current general cross-engine Linux storage/WAL verification is active. The native Linux build target preserves source, image, compiler flags and memory limits; three earlier native-crypto build failures and the stale-review-receipt failure remain preserved. The actual build/wheel/signature and full client reviews match the selected native bytes; completed cohorts were not replayed during review recovery. General storage/codec and final measurements remain pending. Linux test-observer and fixture setup repairs preserved the existing signed wheel and all data/assertion payloads; completed native stages were reused. The archive export now preserves raw Linux filename bytes that Mac filesystems cannot represent; the complete original ARM tree was verified through two independent reads. Core library/SLT payloads are unchanged, with dependency/module proof2420 preserving their exact evidence scope. Remaining Linux Python, storage/codec, functional controls, COPY and SQL-file measurements, final TPC-H/ClickBench measurements, documented coupled performance acceptance and coherent artifact audit remain required. C++ reference SIGSEGV/invalid-UTF8 errors remain explicit; physical iOS hardware is unavailable and unverified without a waiver. Live paths are recorded in `.context/release-verification-queue-20261104.md` and `.context/corpus-resume-state.json`.

Current corrected Mac evidence (2026-11-04): source2253/signed2268 full4870 collection and independent review2279 complete. Rust4826PASS/30SKIP/14documented rawFAIL; unchanged C++ reference4839PASS/30SKIP/1retained referenceFAIL. All75nonpasses reviewed,0unknown/0skipdiff;57whole-file time outliers retained for current coupled measurements. Focused2276 allsixcohorts1893literalrecords each match; allCAST2277 55232cases/110464CAST+TRYqueries perengine match. Both original checkpoint-reader and index-publication races pass inside the current Mac corpus. CAPI2280 is active. These are scoped Mac component results; full selected-client/platform/storage/shell/runtime/performance and physical-device acceptance remain incomplete. See `.context/release-verification-queue-20261104.md` for the serial continuation.

Current corrected-artifact execution (2026-11-04): recovery build2267 and signing2268 completed successfully on frozen source2253. The Mac library SHA256 is 11a1047d91ba57efd71c854b11e530914b494780ad760e9b4f90db5af3c32cfb. Fresh Rust full4870 collection2274 is running after signature authentication under controller2275; focused2276 and all-cast2277 follow serially under2278. Both signed Linux2255 bundles remain ready for their fresh complete corpus runs. No full-corpus, selected-client, persistence/WAL, codec or performance acceptance is claimed by the build/signing receipts.

Current build recovery (2026-11-04): both corrected Linux core bundles 2255 are built and signed, independently indexed in 2265. A host restart interrupted Mac build2260/controller2262 before a successful release terminal receipt; evidence2266 preserves that interruption. Recovery2267 uses the same frozen source2253 and a fresh release rebuild of the three target packages; strict all-target checks pass. Signing2268 precedes every execution. Controller2275 waits for signing before collecting all4870 original Rust cases in macos-full-corpus-2274, with the unchanged completed C++2091 raw reference copied byte-for-byte and its original failure retained. Linux collector2272/controller2273 and focused2276/all-cast2277 are prepared but unexecuted. These preparations grant no corpus, client, storage or performance acceptance. All23 completion requirements remain in scope.

Corrected native checkpoint verification (2026-11-04): frozen source 2253 / signed Linux x86_64 artifacts 2255 pass all 30 Rust and three C++ runs of the unchanged concurrent checkpoint/delete test. Independent review 2263 verifies every raw worker, original source, fixture/signature stability and zero OOM/max events. Together with the deterministic signed red/green and 125 strict component tests, this resolves the observed checkpoint-reader failure for the original case. The existing source-2078 artifacts stay retired; they are not made valid by this correction. Source gate 2264 permits broader corrected verification without granting release acceptance. ARM build 2259 and Mac build/signing 2260/2261 run serially next; all full corpus, shell, C API/ADBC, Python/Go/Swift, storage/WAL/codec, coupled performance and physical-iOS gates remain required.

New correctness fix in progress (2026-11-04): source 2078 / signed Mac 2088 and Linux 2080 are retired from final acceptance. The unchanged concurrent checkpoint/delete test failed on Rust with an invalidated database: destructive metadata conversion encountered active readers. The current C++ control passes and its metadata flush explicitly uses THREAD_SAFE conversion. Rust now copies that metadata block before persistence, keeping old readers alive. Signed deterministic verification fails on the old path and passes after the fix; all nine buffer/storage harnesses pass 125 tests with no ignores, and strict all-target checks pass. Existing lower-memory cache policy is unchanged; the temporary metadata copy is required for correctness and matches C++. The original native SQL case still needs corrected-artifact replay, followed by a new coherent candidate and all final gates. All prior receipts retain their source/artifact scope; none accepts the corrected code. Evidence: checkpoint-reader-regression-2251, checkpoint-reader-component-verification-2252 and concurrent-checkpoint-reader-gap-2250 under the external artifact directory. The goal remains incomplete.

Current recovery (2026-11-04): an external VM/host-controller interruption stopped the prior Rust run at 2,825 of 4,870 cases. Evidence 2237 preserves that partial collection and the stopped container (exit 255, Docker OOM flag false). The existing owned VM is restored with the same CPU, RAM, disk and image IDs. Its previous build-swap file is reactivated; the SQL container still has no swap. Fresh collection 2238 reruns all 4,870 Rust cases from canonical native fixtures under host controller 2239. The completed C++ collection is retained byte-for-byte with explicit provenance: 4,841 passes, 28 original skips and one unapproved SIGSEGV. Fresh-run review 2244 checks the first 12 actual Rust nonpasses; older partial-run dispositions do not accept the new run. Serial root 2241 and independent review tail 2246 restore every remaining gate, including the codec refresh. Current counts are in `.context/corpus-resume-state.json`. No engine memory/cache policy changed, and final release/performance/physical-iOS acceptance remains incomplete.

Current x86_64 checkpoint (2026-11-03): the recovered C++ collection 2215 is complete at 4,870 files: 4,841 passes, 28 original prerequisite skips and one unresolved SIGSEGV worker crash. Independent review 2233 verifies all records, skip clauses, native/source/fixture signatures and zero OOM/max/resource-kill events. The crash in `float_decimal_cast.test` remains raw and unapproved; its core is preserved in evidence 2226. The fresh Rust collection is now running. The original 40-GB, extended-precision and concurrent-index C++ cases all pass. Scoped cast controls 2227 and all remaining client/shell/storage/performance/artifact/hardware gates remain required. A final-artifact codec coverage audit also added the original FSST/DICT_FSST WAL and ZSTD Parquet integrations on all three native targets; signed preparation 2231/2232 is queued, not passed. The goal is incomplete.

Recovery in progress (2026-11-03): the full x86_64 pair is being rerun in collection 2215 with the same signed source 2078 / shipping 2080 binaries, original tests and engine memory limits. The only runtime adjustment is a higher inherited file-descriptor limit. Diagnostic 2214 passed the first unrecorded case on both engines; observation of growing `/proc/<pid>/auxv` descriptors in the translated monitor supports descriptor exhaustion as the cause of the earlier Rosetta stop. The original failed collection and evidence 2213 remain preserved. Serial dispatcher 2222 will resume the unstarted components after the recovered corpus succeeds. Independent AMD nonpass review, final coupled performance acceptance and physical iOS verification remain required; the goal is incomplete.

Latest environment stop (2026-11-03): Linux x86_64 reference full2131 stopped at828/4870 (821pass7skip0SQLfail recorded) with Rosetta temporary-file assertion/actualexit133; no OOM kill and no verdict for the next case. All downstream queues stopped on this prerequisite; their payloads did not run. Evidence2213 preserves the stopped container, raw logs and native fixtures. Native disk has63GBfree and TMPDIRexists. Isolated unchanged nextcase2214 Cpppasses; diagnosis/recovery remains in progress. Current ARM fullSQL2212 and completed Mac/Apple/client receipts remain valid. Final performance and physicaliOS acceptance remain incomplete.

Current verified macOS SQL/C API checkpoint (2026-11-03): both fresh4,870-file collections and independent review2093 are complete on corrected source2078/signed2088. Rust has4,826passes,30shared skips and14documented divergences (11private C++engine ABI cases;3tests expecting OOM where Rust succeeds). C++has4,839passes,30skips and one diagnosed metadata-concurrency reference failure. All75raw nonpasses are retained/reviewed; there are zero unknown nonpasses, skip differences or resource kills. All55individual SQL-file timing outliers are retained; these file timings are not TPC-H/ClickBench performance acceptance. The original concurrent-index case passes on both engines. C API2094passes all30harnesses/155cases/705,024actual assertions; independent2187checks all raw summaries/native/source pins. Assertion totals differ only in the unchanged pending/streaming polling loops. ADBC2095nowpasses64cases/3,040assertions per engine; independent2190verifies all original case names, selected libraries and separate-testbridge/default-restore/signature evidence. Shipping remains547exports/zero private hooks and the same library hash. Workspace2096nowpasses149harnesses/1,083tests with zero failures and seven declared ignores; independent2191verifies every original harness/raw summary/native hash and the exact two added regressions. Required ignored CAST/RE2 supplements remain pending. Matrix2104nowpasses all five fresh CP310–314normalABI cells with independent reviews:31,135matching XMLrecords per engine/30,743passes392retainednonpasses,36typedWAL journeys216encryptedParquet cases18installedADBC environments40typing runs18individualclientworkloads/108samples. CurrentGo2107passes652cases per engine and independent2109fourtypedWAL journeys; Swift2110passes all133upstream/identitycases perengine. Independent2198checks currentGo/Swift/native/typedhandoffs. CorrectedApple2128/independent2126nowpasses all3signedARM SDKs with547exports each,MacSDKrelocation/2normaltypedconsumers/4WAL journeys,all133actualsimulatorSwiftcases,typedconsumerand4additionalcrossengineWAL journeys. Main-disk simulator use is authorized. Physicaldevice runtime/provisioning remains unavailable/unverified/notwaived. CorrectedLinuxx86_64build2082/sign2080nowpasses, alongside ARM2079/2080:both2451inputsource2078 builds have547exports/zeroADBCtesthooks andcurrentcontent signatures. Read-onlycapacity2130confirms64,146,907,136nativefree bytes with unchangedCPU2/RAM24GiB/disk100GiB. FreshLinuxARM Cppfull2131nowcompletes4,870files:4,842passes28originalprerequisiteskips0failures. Independent2206checks all28worker/sourceclauses/nativefixtures/CMS/soleCppimage andzeroOOM/max/resource-kill events;40GBcaseand2Linuxextendedprecisioncasesexecute/pass. ARM Rustfull2131nowcompletes4,870files:4,828passes28skips14documentedrawFAIL. Independent2212reviewsall9,740ARMrecords/70rawnonpasseswith0unknown/skipdifferences/OOM/max/resourcekill events; all28literalprerequisite/source/worker checks andall41individualfiletimingoutliers retained. Original40GB/concurrent-index20001/Linuxlongdouble cases pass onbothcurrentengines. x86_64 Cppfull2131is now active, followedbyRust; theseRosettafunctionalresultsarenotnativex86performance. Equal16GiBengine/20GiBsampledRSS/900s/jobs1/22GiBnoswapbudgets remainunchanged. AMDfullrecords/nonpassreviews andremainingLinuxclients/APIs/shell/storage/Macstorage/COPY/outliers/native130macro/finalartifact/hardware gates remainrequired. Other clients/platforms/shell/storage/WAL/coupled-performance/physical-iOS gates remain required. The goal is incomplete.

Corrected candidate frontier (2026-11-03): source2078 contains the index-publication
fix: the existing DataTable append lock now spans the build scan through index
registration. It adds no cache, buffer or query-memory budget. Controlled2077fails
on old code (indexrowIDs{0}, table{0,1}) and passes after the fix; all10constraint/
index tests and strict storagealltarget checks pass. Linux ARM build2079/sign2080
has547Cexports and zero private ADBC hooks. Its shared-library SHA-256 is
`e53d7d6c32788b472e2bd27dd072201c7db5ffbbc9e50d47496b96efdccab6c1`.

Independent2085checks the unchanged whole original concurrent SQLcase: oldsigned
Rust fails14/30runs; corrected2080passes all30, with3Cppcontrols passing. This
resolves the observed nativeARM race; whole-candidate correctness is not accepted.
Source1959/core1961/Linux2005stay permanently retired from final acceptance; their
original failures/partialcollections/signedpayloads are preserved.

At a verified idle checkpoint, disk-capacity2083changed only the ownedLinuxVMdata
disk60→100GiB. CPU2/RAM24GiB/context/images/stoppedcontainers/existingbuildswap are
preserved; actualnativefree space is64,148,267,008bytes. The original40gb prerequisite
SQLcase now executes and passes on bothCpp and correctedRustARM2084; originalraw
skips remain. CorrectedAMD/originalfullcollections still need verification.

Mac strict/release2087 completes actual0; sign2088 authenticates547Cexports/zero
private ADBC hooks. Current librarySHA:
`2a34c28766702536cbe4a87a5a48a33410b2e0d333d6e3c61e6783da0d7784df`.
Serial nativeverification2092/session68951 now runs full4,870-file pairedMac2091.
Both engines freshlypassed allsixfocused cohorts2089 (1,893records each,0diff)
and all110,464CAST/TRYqueries each2090 (0diff, ICUloaded/UTC). Every fullcorpus
rawnonpass/resource/fileoutlier still requires currentindependentreview. All applicable core/SQL/shell/CAPIADBC/PythonGoSwift/AppleSDKsimulator/
Linux/storageWAL and130nativecoupledspeedRSS/documentedacceptance gates must use
the corrected coherent artifacts. PhysicaliOS is unavailable, unverified and not
waived. The goal is incomplete. Live pointers: `.context/corpus-resume-state.json`.

Earlier frontier text below is historical and retains its original evidence scope.

Open correctness gap (2026-11-03): current source1959 is not release-ready.
Linux Rust ARM's original concurrent_writes_during_index_creation.test_slow
returned indexedCOUNT1,682 instead of20,001 after its grouped table count passed.
The current C++reference passes. Exact unchanged native replay2076 reproduces the
mismatch in14/30Rust runs; all3Cppcontrols pass. This is a new correctness failure,
separate from the documented privateCppABI/expectedOOM cases. Evidence2075keeps
original source/worker/partiallogs and the controlled stop of only the owned ARM
corpus container. Dispatcher2069/session59928 is terminal1; later roles are unstarted.
No full Rust/Linux corpus acceptance is inferred from that incomplete collection.

The controlled storage regression2077 fails on old code with indexrowIDs{0}
versus table{0,1}; after holding the existing append lock across build/publication,
the signed nativeMac harness passes all10constraint/index tests. Strictall-target
storageClippy also passes. No cache/querymemory/buffer policy changed. The corrected
source2078 still needs fresh nativeLinux original-case replay and a new coherent
signed candidate followed by all required final gates. Source1959/1961/2005 remain
retired from final acceptance;2054 rejects their known correctness failure.
Prior component receipts below retain their original native bytes and scope.
The disk-prerequisite gap2071 and unavailable physicaliOS hardware also stay open.

Current frontier (2026-11-03): source1959/core1961 is the signed macOS arm64
candidate after the S3 upload-context fix. Its library SHA-256 is
`e65b5ac5f6e05912a9bd6d81d095445f0b701b82d1c3bacfb0f63c359feafe31`.
Strict checks, nine HTTPFS unit tests, six native control groups (1,893 records
per engine), the permanent S3 regression and 110,464 exact CAST/TRY_CAST queries
per engine pass.

Both complete 4,870-file macOS SQL collections are reviewed in2022: C++4,838pass,
30skip and two raw failures; Rust4,826pass,30skip and14raw failures. All76nonpasses
are classified and retained; there are no unknown verdicts, skip differences or
resource kills. Exceptions remain explicit in `conformance/divergences.md`.
C API1971 passes30harnesses/155cases/745,460assertions. ADBC1972 passes64cases/
3,040assertions per engine. Workspace1973 passes149harnesses/1,082tests with seven
declared ignores; independent inventory2058 confirms the sole additional pass is
the new HTTPFS regression. Shipping1961 retains547C API exports and no private
ADBC test hooks.

All five current macOS Python3.10–3.14 functional cells and independent1980
reviews pass; matrix2024 exits0. Summary2062 verifies31,135matching XML records
per engine,30,743passes and392retained nonpasses,36typed WAL journeys,216encrypted
Parquet cases,18installed ADBC environments,40typing runs and108coupled client
samples across18separate workloads. These client measurements do not establish
macro acceptance; individual rows and warnings remain in
`docs/python-fetch-conversion-parity.md`.

Current Go1982 passes652cases per engine; independent1984 passes four typed
checkpoint/WAL journeys. Full Swift1985 passes133cases per engine. Dispatcher2032
stopped before iOS compilation because the source verifier assumed workspace CWD.
Recovery2063 preserves that failure and verifies the same source/native/certificate
checks from both working directories. New dispatcher2065/session65225 preserved the completed Mac roles. Apple2064 now
exits0; independent2001 verifies all three signed ARM SDK slices with547Cexports,
Mac SDK relocation/two normal consumers/four typed WAL journeys, all133actual
simulator Swift cases, the typed simulator consumer and four additional WAL
journeys. Exact133case IDs agree on C++Mac/RustMac/RustiOS. Simulator runtime uses
the authorized main disk. Physical device execution/provisioning remains unverified.
Both Linux ARM2003/x86_64 2004 builds and signed freezes2005 pass with547Cexports/
zero test hooks each. Dispatcher2065 then stopped on a stale verifier pin in the
corpus script_hashes preparation before any corpus payload. Recovery2067 preserves
that failure and checks both preparation map formats; no engine/test/native or
crypto pins changed. Dispatcher2069/session59928 resumes at corpus2068. ARM C++
collection2010 now completes4,870files:4,841passes/29skips/0failures, actualterminal0.
Reference review2073checks every skip/source prerequisite/worker/nativefixture and
zeroOOM/resourcekill events;28skips match MacCpp, one40gbcoveragegap stays open.
TwoLinuxlongdoublecases execute/pass and the twoMacCppconcurrencyfailures do not
reproduce. Rust ARM collection is now running; both AMD collections and final
Linux-specific dispositions remain required.
Correctness capacity2008 changes only the owned VM8→24GiB, retaining CPU2/disk60/
images/stopped containers/build swap. Both engines use16GiB budgets with20GiB worker
RSS guards,900s/file,one worker and22GiB/no-swap containers. This is correctness
capacity, not performance or a cache-policy change.

Early Linux ARM C++ review2070 identifies one unresolved coverage gap2071:
`distinct_grouping_tpch.test_slow` requires40gbfree native disk; the guest has
about24.2GBfree and skipped it, while current Mac C++passed. This is the only
disk-space prerequisite in the4,870original files. Preserve the rawskip and
execute the unchanged full original test for both engines/architectures with its
prerequisite met before finalSQLacceptance. Current collection remains running;
no prerequisite, corpus filter, native test or memory/cache policy was relaxed. PhaseB2047 (Linux Python, storage/
WAL and full macOS shell) and the130configuration native benchmark2055 are prepared,
not passing evidence. Linux SQL nonpasses still require their own disposition
review after collection. Final artifact audit and documented coupled speed/RSS
acceptance remain required. Preserve `release_on_unpin` and the accepted lower-
memory tradeoff. Physical iOS hardware is unavailable, unverified and not waived.

Old source1634/core1637 and final gate1660 are historical, retired from final
acceptance. Gate1965 permits further verification only. The goal is incomplete.
Live handles: `.context/corpus-resume-state.json`. Evidence:
`.context/artifacts/platform-matrix-20261029/` on the external SSD.
Earlier checkpoint text below is historical; its running/pending descriptions do
not replace this frontier.

# Handoff

State of the DuckDB 1.5.6 → Rust port ("rustdb") on the main line
(`amirbaron/rust-duckdb-port`), updated 2026-11-02, to continue the work in a new session.

## Goal

Every test of DuckDB's sqllogictest corpus passes, except the ones rustdb cannot pass by
design (`conformance/divergences.md`: C++ extension binaries, and tests that expect an
out-of-memory error rustdb avoids by using less memory). Along the way: byte-compatible
storage and WAL with C++ DuckDB, the same C API, a Rust DuckDB engine, and the
documented speed–memory acceptance of `docs/performance-acceptance.md`.

On 2026-11-01 the owner explicitly allowed third-party native crypto, including
OpenSSL and ring's native crypto. This supersedes the earlier literal "no C/C++ in
the shipped artifact" requirement. The DuckDB engine must remain Rust; this does
not authorize shipping the C++ DuckDB engine as the implementation.

The owner updated the goal on 2026-10-23: preserve the measured lower-memory baseline;
roughly 15–20% longer execution with 60–70% less memory on TPC-H and ClickBench is
acceptable. Exact speed/memory parity and outperformance are not required. Do not raise
memory merely to copy C++ caching or close small speed gaps; report individual query
outliers. Functional, correctness and storage/WAL compatibility gates remain in place.
The owner narrowed the client scope on 2026-10-25: complete **Python, Go and Swift
only**, and preserve existing C API and ADBC functionality. Other language clients
are outside this goal. `docs/language-bindings.md` records the current scope.

## Current release verification (2026-11-02)

Current matrix update: all five declared Mac CP310–314functional cells and
independent reviews now pass (index1831:31,135matching XML records per engine,
392retained nonpasses,36typed WAL journeys,108coupled client samples). Current
iOS ARM build1686is the sole heavy job in1819. Earlier phase updates below are
historical; all other platform/client/storage/focused-control and final native
macro acceptance gates remain open.

Update2026-11-03local: Mac CP310–313functional cells and independent reviews pass;
CP314strict build is live. Refer to current verification for exact receipts,
individual client timings and reference-only warning diagnostics. Device query1829
finds12simulated and zero physical devices. All remaining release gates stay open.

The goal is incomplete. The current common engine is frozen source1634, signed
macOS arm64 release1637. Library SHA-256:
`2f34b6d2a2fbeb03bf7a16b873e52f24d33e063b7176e73cf624e5235b9d398d`.
Corrected Python source1742 changes five private binding files; equivalence1749
checks that the common engine, C API, storage, Cargo inputs and cache policy did
not change. Current native gate index1806 and Python reviews1816/1822 identify
exact component evidence; they do not accept the whole distribution.

| Current verified scope | Evidence and limits |
|---|---|
| SQL corpus | Both fresh4,870-file collections reviewed in1714. Rust4,826pass/30skip/14rawFAIL; C++4,839pass/30skip/one known reference failure. All75nonpasses reviewed and retained; no resource kills. |
| CAST and HTTP errors | Signed SQL1639matches all110,464queries per engine, including errors and ICU. Shipping HTTP JSON1713matches complete C++bytes. |
| Workspace | 149harnesses/1,081passes/seven declared ignores in1765. Two functional supplements now run: implemented cast/flat cases1785match; full RE2 library inventory1802passes. Raw unit-only ICU diagnostics remain explicit; signed SQL is the runtime proof. |
| C API/ADBC | C API1661:30harnesses/155cases/704,636assertions. ADBC1662:64cases/3,040assertions each; test bridge separate, shipping library retains547exports and zero test hooks. |
| macOS Go/Swift | Go1668:652cases per engine and four typed WAL journeys1670. Swift1671:132upstream+one identity case per engine. Current SDK relocation/standalone/WAL remains queued. |
| Shell/storage | Mac shell1796reviews395upstream,768differential and21,460byte cases with explicit metadata/native-stack exceptions.399filename fixtures still require Linux. Storage1683/1684passes20typed journeys and40tail recoveries. |
| macOS Python3.10–3.14 | Signed exact-ABI wheels1744/1752, all required functional stages and independent reviews1816/1822pass. CP310–313each match6,891records (6,804pass/87nonpass); CP314matches3,571 (3,527pass/44nonpass). The18client workloads remain separate; no macro acceptance inferred. |

Mac CPython3.10–3.14complete their functional stages and independent reviews.
Serial chain1818is now building CP314. Apple1819then builds/signs required ARM
slices and runs SDK consumers/full simulator tests; typed iOS1820follows, then
Linux build/sign1821and native-filesystem shell follow-up1825. Focused current-image
HF/TLS/S3/secret controls1827then refresh the historical component evidence. These are pending
jobs, not accepted results. Physical-device runtime remains unverified.

Required targets are macOS arm64, iOS arm64 device/simulator, and Linux arm64/
x86_64. Mac Intel, other Apple families and additional language clients are out of
scope. Keep Python/Go/Swift and existing C API/ADBC coverage intact. Linux full
SQL/API/ADBC/client/storage/WAL, all applicable current signed artifacts, remaining
Python cells and native130-query TPC-H/ClickBench coupled speed/RSS/outlier review
remain required. Preserve uncached `release_on_unpin`; no memory increase to chase
small speed gaps. The accepted COPY tradeoff remains conditional on final macros.

Continue from `.context/corpus-resume-state.json`, not historical process IDs below.
Use one heavy job, jobs1/low priority and no subagents. Evidence stays under
`.context/artifacts/platform-matrix-20261029/`; simulator runtime may use the main
disk. [Current verification](current-source-verification.md),
[platform matrix](release-platform-matrix.md) and
[performance acceptance](performance-acceptance.md) record remaining gates.

## Historical release verification (2026-11-01)


Frozen source1337/signed macOS arm64 candidate1344 completes all4,870 original
SQL files:4,826 pass,30 skip and14 documented divergences, with no crashes,
timeouts or resource kills. The divergences are11 private C++ engine ABI demos
and3 tests expecting OOM where Rust succeeds. Stable C ABI extensions remain
required. The exact C++934 full baseline and its explicit reuse lineage are
preserved separately; raw failures are never converted into passes.

Workspace build1361/runtime1410 completes148 harnesses:1,066 tests pass, zero
fail and7 are explicitly ignored. Review1412 leaves two ignored functional
supplements outstanding and identifies five diagnostic tools. Final C API1360
passes30 files/155 cases/747,104 assertions on candidate1344. Both engines finish
395 upstream shell cases (393 pass,2 skip), with matching IDs/dispositions.
Full Mac shell review1421 covers21,460 byte cases:20,385 exact matches,676 native
stack suffixes and399 unavailable filename fixtures that remain required on
Linux. The768 differential has4 build-ID/1 native-frame exceptions, no unexpected
difference. Native Mac ADBC1434 passes64/3,040 assertions each; storage1437
passes20 cross-engine journeys/40 recovery checks; Go1438 passes652 cases each
plus4 independent journeys1425; Swift1443 passes132+1 cases per engine. First
Python cell tail1476 now builds CP310 Linux x86_64 in the restored existing VM,
with complete Perl build prerequisites; Rust/OpenSSL versions are unchanged.

The goal remains incomplete. All15 Python ABI/platform cells, installed Python
ADBC, Linux client/API/storage suites, Apple/Linux artifacts and relocatable
consumers, Swift WAL/iOS runtime and native130-query coupled speed/RSS acceptance
remain required. Continue
from the live process and receipts recorded in `.context/corpus-resume-state.json`;
see [current verification](current-source-verification.md). Keep one heavy job,
jobs1/low priority, no subagents, and preserve SSD evidence and the accepted
uncached lower-memory policy. Main-disk simulator work is explicitly authorized.

## Prior component history

Persistent config-refresh metadata now interoperates in both directions on signed
1135/1136:two create/other-engine-refresh/original-engine-reopen journeys,six native
stages. Direct-provider BOOLEAN validation matches C++,fixing over-permissive casts
found by1131;14 signed refresh cases pass on both engines. Current regressions pass
36wire/31TLS/40transactions(644matchingobservations)/155CAPI andwrite accounting.
Audit1141/source1142 preserve the development checkpoint. See
`docs/persistent-refresh-interoperability.md`; concurrent/lifecycle and final
release/client/platform/performance acceptance remain open.


Config-provider credential refresh is verified in signed1117/1118:13 independent
SigV4 cases pass on both engines,including GET/PUT/multipart/list and endpoint
replacement. Three isolated signed units and strict1120/fresh1116 pass. Current
regressions pass36 wire,31TLS,write controls,40 secret-transaction cases/644 matching
observations and155 C API cases. Audit1129/source1130 preserve this scoped
component; nested refresh credentials are deliberately redacted by default. See
`docs/s3-config-credential-refresh.md`; broader refresh/lifecycle/persistence and
final release/client/platform/performance acceptance remain open.


S3 Location redirects now precede region retries, with measured Curl/httplib method
rules and limits. Signed1088/1089 passes36 wire cases/405 outcomes,80 policy cases
per engine,4 URI/proxy units,31 TLS cases,155 C API cases and existing write controls.
Binary PUT success bodies are drained without UTF-8 decoding; the independent
before/after failure is preserved. Cross-origin credentials are stripped, an explicit
exception to C++ session-token forwarding in38 synthetic cases. Audit1097/source1099
preserve this development component. See `docs/s3-location-redirect-parity.md`.


Plain HTTP proxies now use absolute-form forwarding; HTTPS retains CONNECT/TLS.
Signed1063/1064 matches314 outcomes across28 independent S3/proxy cases, including
Basic proxy auth and420022-byte method-looking upload. Two protocol units,31 TLS
cases/293records and155 C API cases pass; strict1061/fresh1062 and audit1068/source1069
preserve evidence. The extra S3 ETag SQL caret and97-versus73 requests remain
explicit. See `docs/http-forward-proxy-parity.md`; this is development verification.


S3 version pinning now uses initial HEAD/GET metadata only, matching C++ when a
version first appears on a later range body. Signed1048/1049 passes23 independent
S3 cases and256 matching status/row records, plus155 C API cases; strict1046,
fresh1047 and audit1052/source1053 preserve evidence. One extra Rust SQL line/caret
and82-versus62 requests remain explicit. See `docs/s3-metadata-version-pinning.md`.


Encrypted cross-engine matrix1041 now passes all GCM/CTR x v0/v1 profiles on signed
Mac ARM64 development1031 versus C++934:16 checkpoint/nonempty-WAL receiver
mutation/checkpoint/original-readback journeys and32 incomplete-tail recovery
checks,88 native process stages. Audit1042 checks56 physical encrypted headers;
source1043 preserves the reusable authenticated harness and current code. See
`docs/encrypted-storage-cross-engine-parity.md`. These are current development
receipts; final release and other-platform/client persistence gates remain.


Catalog-entry autoload now loads missing Rust providers and retries typed lookup.
PRAGMA preprocessing publishes current settings, and active statements see newly
registered extension defaults while retaining session overrides. Signed component
1031/1032 passes all34 original encrypted/HTTPFS files on BOTH engines, with zero
skips, including four encrypted WAL files;12 integration cases and155 C API cases
pass. Strict workspace1026/fresh1030 and audit1035/source1036 preserve evidence.
See `docs/catalog-entry-autoload-parity.md`; all15 individual file-time outliers
remain explicit. Those original files are same-engine cases; subsequent1041 provides separate
cross-engine development proof. Neither is final release persistence acceptance.

The prior checked arithmetic/WAL component fixes all nine original failure files,
passes190 affected files/five exact C++ skips,20 integration cases and155 C API
cases (`docs/arithmetic-wal-recovery-parity.md`). The later CSV ownership fix halves
large-gzip COPY/readback RSS without caches; original-budget gzip passes96.187s/
4580560KiB sampled RSS. Its539-file COPY comparison matches C++ (518pass/21skips),
with all27 file-time outliers retained (`docs/csv-copy-memory-parity.md`). Preserve
those earlier immutable images/source counts separately from the latest component.

Final common-source signed release/client/platform, full SQL/shell/C API/ADBC,
Python/Go/Swift, cross-engine checkpoint/nonempty/torn/encrypted DB/WAL and coupled
native speed/RSS/outlier acceptance remain open. Other HTTPFS/lifecycle behavior
still needs verification. Goal remains ACTIVE/incomplete. Current execution state
is `.context/current-verification-status.md`.

### Prior source frontier (2026-10-30)

The owner removed **Mac Intel support** from the required goal and authorized
internal storage for iOS simulator work or other work blocked on the SSD. Required
targets remain Mac arm64, iOS arm64 device/simulator and Linux arm64/x86_64. Preserve
the existing Intel evidence, but do not spend final-release work refreshing it.

The dedicated internal iOS 26.5 simulator now runs the signed arm64 Swift consumer.
Its typed checks and four real C++/Rust checkpoint/nonempty-WAL journeys pass,
including receiver mutation/checkpoint and original-engine readback. The owned
simulator is shut down with data preserved. Three-slice arm64 Apple packaging,
whole-SDK signatures and a relocated consumer pass without Intel inputs. The full iOS Swift suite passes; wider engine suites and physical-device
provisioning remain open. See
`docs/apple-swift-package.md` and `docs/release-platform-matrix.md`.

Linux x86_64 runs through Rosetta in the dedicated ARM Linux VM, not native
x86 hardware. Source 46 passes full-LTO build/signing, native preflight, all
155 C API cases and five literal C++ process-memory-limit comparisons. Its
container default is corrected from 6.1 GiB to C++'s 5.5 GiB, without increasing
memory or restoring caching. Both engines pass 392 upstream shell tests/three
matching skips. The complete differential rerun retains 19 raw differences. Four targeted
startup/path/native-frame checks pass after further harness repairs; JSON/color
ordering gaps remain open. Linux x86_64 Go now matches all 652 cases and passes
four independent typed checkpoint/nonempty-WAL journeys. See
`docs/linux-shell-parity.md` and `docs/linux-x86_64-go-client-parity.md`.
See `docs/linux-process-memory-parity.md` and `docs/linux-x86_64-native-preflight.md`.

The canonical source-39 pair ran all 4,870 SQL files: Rust 4,779 pass/75 matching
skips/15 existing exceptions/one shared gzip OOM. C++ has 4,793 passes/75 skips,
the same gzip resource failure and a VARIANT TPC-H timeout. The unmodified
ratchet fails on gzip. These original failures and 21 individual whole-file
outliers remain open; historical component results do not accept the final release.

The source-43 embedded iOS framework now passes all 132 upstream Swift cases
plus one exact loaded-image identity case on the actual iOS 26.5 simulator.
All required Apple arm64 slices and Mac arm64 C API 155 cases are refreshed;
physical-device and wider iOS core/C API/ADBC gates remain open. Original C++
Python controls for all 15 required CP310–CP314/target cells are prepared and
signed, but this does not verify any additional Rust ABI cell.

Final common-source signed release verification, remaining supported Python ABI
coverage, full applicable target suites, coupled native TPC-H/ClickBench refresh
and individual outlier dispositions remain open. The accepted lower-memory policy
and COPY tradeoff are unchanged; historical benchmarks do not accept newer artifacts.

### Preserved component frontier and history

The sections below retain earlier checkpoints. Their “current,” “next” or
“pending” wording applies to those recorded candidates, not the latest scope above.

The latest Mac Python wheel also validates the named-memory and ArrowString fixes:
both complete Arrow19/21 matrices, all focused/package/non-fast/typing/ADBC/producer
controls, eight typed WAL journeys and48 encryption cases match fresh C++ controls.
Current wheelcfe1b176…/nativee5d8b108…; Python-string time/RSS1.180x/0.992x,
Arrow-string0.165x/0.826x. See `docs/macos-python-client-parity.md`. Other Python ABIs,
architectures, iOS runtime and all final integrated native/performance gates remain open.

Python named-memory correctness is the newest Linux client frontier. The signed
source28 wheel maps named connections to memory instances and uses byte-string
pool keys, fixing persisted files/lifetime, `chdir` dependence and path-spelling
aliasing. Eleven controls per Arrow profile, both full fast matrices and all
supplemental/package/typing/ADBC/eight typed WAL/48 encryption gates pass.
See `docs/python-named-memory-parity.md` for hashes, rejected intermediate and
coupled measurements; Python-backed strings retain the1.217x timing outlier.
The iOS arm64 device and simulator native slices are built/content-signed, and
the current macOS native cache fix passes155 C API cases plus independent controls.
iOS runtime is pending CoreSimulator SSD access. macOS Python refresh and other
architectures/packaging/runtime/final integrated gates remain open.

Linux core resource follow-ups now pass both engines: the unchanged4.3008GB gzip
round trip under7 GiB RAM+8 GiB SSD swap, and the VARIANT SF1 checkpoint/restart plus
all22 official answers under7 GiB RAM/no swap with a900-second bound. The C++ VARIANT
control takes332s, beyond the original300s timeout. Gzip swap peaks remain an explicit
resource outlier (Rust2.47GB versus C++1.39GB). These diagnostics preserve original
canonical failures and do not establish speed–memory acceptance. See
`docs/linux-core-resource-followups.md`. Apple target-toolchain preparation is next.

Linux client frontier (2026-10-30): signed arm64 Go matches652 pinned root cases
and four independent typed checkpoint/WAL journeys. Native ADBC matches64 cases/
3,040 assertions on both engines, plus feature-free public-ABI controls. Swift
matches132 upstream+identity cases on both engines; relocated packages/deployed
consumers and four typed checkpoint/nonempty-WAL journeys pass with authenticated
payloads and exact loaded-image identities. See the Linux Go/ADBC/Swift client reports.

The newer Python ArrowString scanner candidate captures immutable buffers at each
Pandas bind and converts only one engine chunk at a time. Both complete Arrow19/21
fast matrices,23 focused controls per profile, the71-case non-fast cohort/eight shared
skips, object-buffer boundaries and installed stubs/exports/typing/ADBC checks pass.
The current wheel is3b7db7f7…/native818d5153…; eight typed persistence journeys and48
encrypted-Parquet cases also pass. Arrow strings measure10.90ms/149.23MB versus
C++79.56ms/195.65MB; Python strings remain1.217x time/1.004x RSS. The early whole-frame Arrow snapshot was
rejected because it missed C++'s observable in-place mutations on repeat execution.
See `docs/python-arrow-string-scan-parity.md`. This does not close final core,
performance or other-platform acceptance.

Newer Linux core frontier (2026-10-30): wide integer AVG finalization now follows
the target's native long-double precision. Each219,668-case standalone Linux/Intel
bit matrix has zero differences; the integrated candidate passes workspace Clippy
and50 signed debug functions/SDK tests. Optimized signed release tests also pass;
the affected514-file numeric cohort has510 passes,two exact C++ skips and two
unchanged documented exceptions, with both AVG failures fixed and no regressions.
This closes neither final release acceptance nor the broader platform/client
matrix. The earlier full Linux corpus and155-case C API result are pre-fix controls;
see `docs/integer-average-precision-parity.md` for scope and remaining gates.

Python object-buffer scanner component is verified: signed wheel3,17 permanent
boundary outcomes in each Arrow19/21 CPP/Rust environment, both full fast matrices,
non-fast71/eight shared skips, stubs/typing/installed ADBC, eight typed file/WAL and48
encrypted-Parquet cases pass. String scans improve60.71→43.39ms and112.97→93.20ms,
with essentially unchanged RSS;1.21x/1.61x timing outliers remain explicit. Candidate2
was rejected despite full-fast green after a custom buffer protocol counterexample;
source3 fixes it. See `docs/python-object-buffer-parity.md`.

Current core work is a separately verified Parquet schema-evolution component.
It now maps requested fields and uses the existing builtin `remap_struct` for
missing/disjoint nested STRUCT/LIST/MAP fields. Explicit schema whole-column behavior
and binder error categories match the reference controls. Source7's correct values
concealed a measured row-copy regression (14-thread whole-struct8.61ms/162MB versus
preserved2.86ms/119MB), so it is not accepted. Source9 references vector fields/heaps,
handles sparse selections, and matches C++ compact-type validation diagnostics.
Workspace Clippy, nine signed SDK tests in debug/release, and109 affected tests pass
(two unchanged ignored Snappy tools). Native2 build/signing,13 literal C API controls
and four-way speed/RSS checks pass; vectorized remapping restores the whole-struct
baseline. The479-file affected SQL cohort passes473 files with six exact C++ skips
and zero regressions. Final integrated performance acceptance remains open.
See `docs/parquet-schema-mapping-parity.md` and `.context/schema-projection-next.md`.

Required platforms are now owner-confirmed: macOS+iOS devices/simulators and Linux
x86_64/arm64. Other Apple families and Windows are outside scope. The isolated Linux
runtime is running on SSD. Linux arm64 passes42 signed debug SDK tests,eight signed
optimized native smoke checks and all30 upstream C API files (155 cases/862,010
assertions). The unchanged full-LTO release build requires8GiB of isolated SSD
compiler swap; runtime tests disable swap. Engine inputs are unchanged; GCC harness
portability fixes preserve all assertions. The C++ reference and all runtime test
assets are signed; the full4,870-file paired Linux SQL run is active. An initial
diagnostic lacked demo-extension assets; that setup is repaired and its output
preserved. Broader
target and final release gates remain unverified. See
`docs/linux-arm64-native-preflight.md`.
See `docs/release-platform-matrix.md`.

The signed native images and130-query performance acceptance below are preserved
controls, predating this Parquet candidate. Final integrated verification must use
its eventual signed artifacts. Goal remains active.

## Current native checkpoint and final validation (2026-10-29)

Current signed native candidate is Resident source1 (969 overlay/967 guarded inputs).
Native ALTER PRIMARY KEY/WAL streaming and constraint-order restore are implemented;
checkpoints keep untouched old-layout subtrees unloaded. Both engines now pass two
million rows at 1 MB with spill disabled. Clippy, nine SDK tests per signed profile,
23 index tests and 141 broader tests pass. The full SQL corpus is 4,781 pass/74 exact
C++ skips/15 documented exceptions, zero crashes/timeouts/regressions, all 1,522
fixture hashes stable. C API 155 cases/728,156 assertions and 52 cross-engine recovery
journeys pass. See `docs/art-resident-checkpoint-parity.md` for hashes and remaining
recovery-close outlier (Rust about 18 ms / 61–62 MiB versus C++ 4.4 ms / 59 MiB).

Final workspace unit/integration tests pass 1,001 cases across 141 signed executables;
seven existing diagnostics/probes remain ignored. Shell passes 392 tests/three shared
skips plus 768 differential/46 PTY cases with zero unexpected differences. Current
signed Python Arrow19/21 fast matrices match C++ exactly; non-fast71/eight skips,
typing/installed ADBC and eight typed file/WAL journeys pass. Go652 plus external
consumer/four journeys and Swift132+identity, relocated/standalone distribution/four
journeys pass. Native ADBC64/3040 passes. Client string scans retain1.73x/1.92x time
outliers. See `docs/final-client-verification-20261029.md`. Full signed TPC-H/ClickBench
run is complete:130 configurations pass, with accepted aggregate speed–memory
tradeoff and weighted sums/peak RSS/all63 outliers documented in
`docs/performance-final-native-20261029.md`. Current Python-only object-buffer candidate
is rebuilding separately; native engine bytes remain unchanged. Broader core/backend
and platform acceptance remain pending. Required platforms are macOS arm64/x86_64,
iOS arm64 devices and arm64/x86_64 simulators, and Linux arm64/x86_64;
current-host evidence must not imply unverified platforms. Goal remains active.

Earlier component checkpoints below retain their original evidence and artifact IDs.

## Native ART persistence/WAL checkpoint verified (2026-10-29)

Current native candidate is ART source14 (969 overlay/967 inputs). Expression and
CREATE INDEX WAL buffers restore natively, legacy v0.9.1 allocator metadata loads
lazily, and creating WAL transactions publish indexes after commit. Automatic
shutdown preserves WAL while deferred expression-key mutations await binding.
Clippy, eight signed SDK tests per profile and 138 broader tests pass. The affected
796-file SQL cohort has 777 passes/19 exact C++ skips/zero regressions. C API 155
cases pass 820,026 assertions. All 28 cross-engine plain/encrypted/clean/torn-WAL,
transactional/string-key, mutation/checkpoint/readback journeys pass. C++ and Rust
both pass the cold 1 MB no-spill checkpoint. See `docs/art-persistence-parity.md`
for current immutable hashes and the separate shared deleted-key reference fault.

Goal remains active. The Python wheel still predates dictionary/ART fixes. Review
remaining observable core/memory exceptions, then refresh all final signed artifact
SQL/unit/shell/C API/ADBC/Python/Go/Swift/storage/WAL/performance gates. No additional
clients, table cache or exact speed/memory parity are required.

## Reusable Parquet dictionary repair verified (2026-10-29)

Current source4=965overlay/964inputs. Parquet dictionaries share stable size/identity
metadata including NULL, preserving compression through buffer-managed COPY.
Original10/100MB tests nowPASS without spill/accounting changes. Clippy and four
signed SDK tests per profile pass;202 broader tests pass(two optional Snappy tools
ignored). Native images strictly signed,547exports/zeroADBChooks.693SQL=684pass/nine
exact C++ skips/zero regressions.155CAPIcases/775418assertions and12 cross-engine
Parquet files/reads pass. See docs/parquet-dictionary-memory-parity.md. Older Arrow
wheel's6733 full fast records remain before-dictionary evidence; final refresh needed.
Next expression-index WAL/persistence audit and other remaining core contracts,
then all final signed artifact/performance gates. GoalACTIVE, notcomplete.

## Arrow producer checkpoint and immediate COPY repair (2026-10-29)

Current signed images source7=964overlay/963inputs. Native projection-aware producers
match18 frozen C++ controls, including runtime filters/prepared refresh/runtime
EXPLAIN; signed debug/release pass.46 broader tests/Clippy/155CAPIcases pass. Signed
Python wheel installed in Arrow19/21 matches62 client controls each and complete
3241/3492-record fast matrices. Public raw Arrow C APIs share an explicit reference
projection/filter limitation; correct projection-aware adapters are verified separately.
The693-file broader SQL audit is FAILED:682pass/nine C++ skips/two constant dictionary
Parquet COPY OOM regressions. Retained post-COPY/pre-codec images also fail them.
Next repair reusable Parquet dictionary size/identity metadata so ColumnDataCollection
retains compression under10MB/100MB, preserving raw-batch accounting and accepted
performance policy. See docs/arrow-producer-parity.md. Whole goal remains active;
other core audits and all final artifact gates remain.

## Signed aggregate/native checkpoint (2026-10-29)

Source5 has961overlay/960build inputs. Callback-family and eight aggregate bind-data
comparisons now match C++; base bound-expression equality checks logical return types.
C API simple-update capability selects the reference physical path. Clippy passes;
signed debug/release each match36 full SDK plans/values/raw names plus eight native
return-type controls.142 broader affected tests pass (one existing optional cast tool
ignored). Actual native build exited0; frozen images signed;547exports/zeroADBChooks.
50 complete native physical/serialized plans/values/metadata controls match C++.
324 affected SQL files yield323pass/one exact C++ skip, no regressions. All155CAPIcases/
747436assertions pass. Three additional multi-row ordered C API cases expose invalid
C++ constant state arrays; Rust valid-pointer sums and literal plans are verified
separately, with the narrow exception documented in conformance/divergences.md.
See docs/aggregate-equality-parity.md and docs/current-source-verification.md.
Remaining core audits and full final corpus/shell/selected-client/ADBC/persistence/WAL/
coupled performance acceptance remain; goalACTIVE, notcomplete. Python/Go/SwiftONLY,
accepted lower-memory baseline and owner-accepted COPY tradeoff unchanged.

## Signed FSST/native checkpoint (2026-10-29)

The NUL-candidate discrepancy is corrected: reproduce C++ erase/reinsert order,
QSymbol hash and heap ties. Source3 has946overlay/945build inputs; workspace/all-target
Clippy passes. Signed common/storage debug/release each pass124tests,0ignored.
All73 controlled encoder corpora match exact tables/records;146 cross-decodes pass.
Shipping build exited0; immutable native images are signed with547CAPIexports and
zero ADBC test hooks.190 affected SQL files yield186pass/four exact C++ skips;
all155CAPIcases/797774assertions pass.12 bidirectional FSST/DICT_FSST checkpoint,
nonempty-WAL and torn-tail journeys pass with receiver mutations and final readback.
Twenty immutable raw database/WAL inputs remain on the SSD. See `docs/fsst-parity.md`
and `docs/current-source-verification.md`. No full-goal acceptance is claimed.
The next confirmed core gap is aggregate callback equality; continue
`.context/aggregate-next.md`. Full final SQL/shell/selected-client/ADBC/encrypted-WAL
and coupled performance/outlier gates remain. Python/Go/SwiftONLY; preserve the
accepted lower-memory baseline and owner-accepted COPY tradeoff.

## Owner COPY performance decision (2026-10-29)

The owner accepted the documented memory-bound COPY throttling tradeoff, conditional
on the full final TPC-H/ClickBench baseline staying in the approved speed–memory
range. The pending preference question is resolved. Keep all individual outliers
visible; final artifact/correctness/client/persistence gates remain open. See
`docs/performance-acceptance.md` and external
`performance-policy-20261029/copy-acceptance/owner-decision.json`.
Artifact reads and an actual write/readback now succeed on the mounted SSD; the
previous OS access denial was not reproduced in this check. The goal was marked
blocked before this owner reply; the optimal/splitter checkpoint remains in
`.context/optimal-next.md` for continuation.

## Latest signed codec/native integration (2026-10-29)

The source9 shipping build now exits0 and all three images are frozen/strictly signed.
The new immutable library fce108a13835cc3698acf67c4b69e38327d2dea4b349a0e04e1b297ab3c5e94c
retains547exports/zero ADBC test hooks. All20 public Parquet files pass opposite-engine
and own-engine reads, covering compression levels and70MiB LDM-triggering values.
C API refresh passes30files/155cases/751094assertions on the actual selected image.
See docs/current-source-verification.md and codec report. Remaining core audits and
full final SQL/shell/clients/ADBC/WAL/performance gates remain open. Goal active.

## Latest automatic-LDM component and shipping refresh (2026-10-29)

Automatic LDM now matches the preserved default C++ counterexamples. The new
known70MiB,132MiB window-wrap, diverse and chronological context controls pass;
all46 new goldens are retained. Source9 preserves943entries/942build inputs.
Workspace/all-target Clippy passes, and signed debug/release each pass25codec
tests with0ignored. The shipping CLI/C API/SQL-runner release build is active;
freeze/sign only after its actual parent exit0. No new shipping or whole-goal
acceptance is claimed yet. Continue .context/ldm-next.md for handles/commands.
Final SQL/shell/C API/ADBC/Python/Go/Swift/persistence/WAL/performance gates and
other core audits remain open. The owner-accepted COPY tradeoff is preserved.

## Resumed optimal/splitter verification and remaining LDM (2026-10-29)

SSD reads/writes now succeed and the user resumed the full goal. The working optimal
parser/splitter matches default C++29/29 larger frames,12/12 nine-MB streams and32/32
chronological context frames. All-source Clippy passes; signed debug/release each
pass23codec tests on source8 (938entries/937inputs). The earlier access interruption
and failed fixture wiring are retained historical evidence, not current blockers.

Automatic LDM is the next confirmed gap: two level22 mixed default streams differ;
a diagnostic disabling only C++ LDM matches both. Public C++ Parquet COPY of one70MiB
value at compression level22 reaches the automatic-LDM parameter range. Preserve
these counterexamples and implement the matcher/candidate/window/reset behavior.
Continue .context/ldm-next.md and docs/zstd-strategy-parity.md. Final shipping/core/
selected-client/corpus/shell/WAL/performance gates remain open; goal active.

## Current working optimal-parser stage and access condition (2026-10-27)

The working optimal parser passes768 default small-window C++ frames and1536
opposite decodes. Explicit C++ no-split diagnostics pass41 larger/stream frames;
those diagnostics do not waive default splitting. The retained default larger
cohort is9/29 before the new splitter. A splitter implementation is now written
but has not compiled or run: macOS denies reading/writing the external artifact
directory with EPERM despite the correct mounted/writable volume and252GiB free.
Restoration of Conductor's SSD access was requested. No large-output fallback or
permission/mount/link changes were made. Small source/provenance notes are local.
Continue .context/optimal-next.md after verifying access; old signed source4 is a
before-optimal control. Goal remains active; no final codec/release claim.

## Latest EXPORT and compression audit checkpoints (2026-10-27)

The confirmed EXPORT gaps are fixed in the retained pre-ZSTD shipping checkpoint:
160 complete public plans match C++ literally, all14 signed SDK tests and155 C API
cases pass, eight cross-engine export/import journeys pass, and installed Python
Arrow19/21 registered fsspec exports match C++ metadata/rows without local URI files.
See `docs/export-plan-parity.md`. This is not final whole-port acceptance.

The current ZSTD source implements hash-chain/row Greedy/Lazy/Lazy2 plus delayed
binary-tree BtLazy2, including streaming extDict and reset/index lifecycles.
The newest tree stage adds257 exact fresh C++ frames,514 opposite decodes and32
chronological context frames. All prior small-window/row/default controls remain
green. Signed debug/release each pass19 codec tests; workspace/all-target Clippy
passes. External `zstd-strategy-parity-20261027/source-4` preserves928entries/
927build inputs. Optimal parsing/tree matching and high-level splitting remain
open. Shipping artifacts have not been rebuilt for these codec changes. Continue
`docs/zstd-strategy-parity.md` and `.context/zstd-next.md`; earlier full corpus/
client/shell/performance checkpoints remain before-stage evidence. Goal active;
final signed release and coupled performance acceptance remain required.

## Latest encrypted-Parquet component stage (2026-10-27)

A completion audit and fresh C++/Rust probes exposed supported footer-key encrypted
Parquet writing/COPY FROM still unimplemented in Rust. The working implementation now
uses shared RustCrypto AES-GCM for 16/24/32-byte keys, matching module/footer framing and
configuration serialization. Three signed end-to-end SDK tests and 38 signed crypto/
Parquet unit tests pass, with two existing ignored Snappy tools. Workspace/all-target
check and Clippy pass. The complete overlay has 913 entries/912 build inputs.

Shipping images are signed; all 48 separate-process C++/Rust cross-read/COPY FROM
file cases pass (three key sizes, four codecs, both writers/readers). Shipping C API
retains 547 exports and zero test hooks. The signed Python wheel now passes 24 local/registered-memory encrypted-file
journeys in each Arrow 19/21 environment. Cross-engine reads and five invalid-input
controls per journey pass; all paired full error types/messages match C++ literally.
Both full fast Python matrices match C++ exactly (3,241/3,492 records). Both
upstream encrypted-Parquet SQL files also pass on each engine with the HTTPFS
prerequisite explicitly replaced for these supplemental runs; SF1 export/import
and all 22 answers through imported tables and Parquet views are covered. C API
is refreshing on the new shipping library. All prior
source-5 full corpus/client/performance checkpoints below remain preserved before-stage
controls and cannot substitute for final verification of these changes. See
[encrypted Parquet evidence](parquet-encryption-parity.md). The goal remains active.

## Next confirmed core gap (2026-10-27)

The encryption-stage C API refresh passes 30 files/155 cases/747,516 assertions.
A fresh public hash audit confirms all 30 VARIANT control expressions still differ
from C++. Frozen C++ recursively combines nested STRUCT fields and folds LIST/ARRAY
children into the existing seed; Rust currently reduces nested fields first and
combines once. Follow `docs/nested-hash-parity.md` and external
`nested-hash-parity-20261027/before-manifest.json`. The working nested-combine fix now passes workspace/all-target checking,
Clippy and all 25 signed row-layer unit tests. Its release SDK test is building
against 48 frozen C++ controls across constant/stored/selected and multi-argument
hashes. Source2 has 906 overlay files/905 inputs (Python bytecode caches excluded).
The first signed SDK execution exposed a JSON-empty-object hash counterexample;
its failure is preserved. Source3 builds a diagnostic SDK that reports every
mismatch. C++ reserves an offset-width slot even for empty containers; the JSON
converter omits it, unlike the ordinary typed VARIANT converter. See the nested
hash document for retained counterexamples. The full diagnostic isolates only
empty JSON objects among the initial48 controls. The JSON layout correction and
seven added stable C++ JSON controls are now in source4; Clippy passes and the
55-control signed release SDK now passes all 660 expected hash comparisons. Shipping
CLI/C API/SQL runner images are rebuilding from source4. Four C++ storage self-controls pass after
explicitly selecting required v1.5.0 storage. This component remains under
verification. Do not run redundant final-artifact gates on the encryption image before resolving
this confirmed core gap. Final performance acceptance still remains required.

## Signed nested-hash public/storage checkpoint (2026-10-27)

New signed shipping images preserve 547 C API exports/zero ADBC test hooks. All 55 public
hash/group/join controls and fully initialized 5,000 mixed rows match C++ literally.
All eight plain/encrypted bidirectional checkpoint/nonempty WAL journeys pass, including
hash indexes/generated columns/constraints/receiver mutation/original-writer readback.
The raw padded-VARIANT hash counterexample is C++ allocator instability, confirmed
by 423/5,000 differences between identical C++ processes; logical bytes/metadata and
all normalized hashes match. This is a narrow documented exception, not a broad
comparison mask. See `docs/nested-hash-parity.md` and external
`nested-hash-parity-20261027/{public-hashes-2/verification.json,storage-1/verification.json}`.
The current C API suite passes 30 files/155 cases/727,530 assertions with actual
loader-path/signature/source verification. The affected 760-file SQL cohort passes: 752 pass, seven exact C++ skips, one
existing avoided-OOM failure, with every verdict unchanged and complete fixture/
source/signature verification. The ordered COPY audit now confirms the listed missing manager: repeated
14-thread/256MB controls show Rust 666.1 MB median versus C++ 426.0 MB, with Rust
93.9 ms versus C++ 246.3 ms. Skewed Rust copies reach 905.3 MB; C++ returns OOM.
See `docs/batch-copy-memory-parity.md` for exact scope, safeguards and next
implementation. The first candidate now uses buffer-managed raw collections,
reservation-derived worker caps, raw/prepared accounting and streaming format
preparation. The first signed SDK passes error recovery and CSV, then hits its
180-second watchdog in pressure COPY; the missing worker-finish minimum-index/
wakeup handoff is now corrected. Source5 Clippy, all four signed SDK cases and
all 25 signed row-layer units pass (910 files/909 inputs). C++ controls pass all
four scenarios with COPY still at 96 MB and separate validation at 512 MB. Shipping
images are rebuilding for independent output and coupled before/after timing/RSS.
The first shipping measurement confirms lower memory but unacceptable runtime
regressions: regular14-thread/256MB saves33.9% versus old Rust for4.47times
the runtime;512MB saves8.8% for3.81times. All33successful files cross-read and
all payloads/order match. A profile and frozen C++ handoff review identify
unconditional local preparation after waking helper tasks; next restore the
C++ conditional handoff and retained PROCESSING_TASKS resume phase. The handoff
alone passes all four signed SDK cases (source6); the completed resume-state
source8 passes Clippy and all four signed SDK cases (0.66 seconds). The second
shipping build is signed and the36samplecohort completes with33successful
files independently cross-read for every payload/order. Regular14-thread256MB
newRust303.0ms459.5MB versus C++246.6ms463.8MB; oldRust87.4ms665.0MB.
New/C++ averagebusycores match1.69/1.72, while oldunaccountedpath uses5.98.
The512MB/skew costs remain explicit; user preference on documented COPY tradeoff
is pending. The current C API suite passes 30 files/155 cases/725,896 assertions;
both supplemental encrypted-Parquet SQL files pass on each engine. Expanded
1,059-file SQL coverage passes: 1,047 pass, 11 shared skips, one documented
avoided-OOM assertion; every verdict/failure payload is unchanged, with all
fixture/source/signature guards. The signed source8 Python wheel now matches both
complete Arrow fast matrices, all79non-fastrecords, installed ADBC/file/UDF
handoffs and all eight15-column cross-engine persistence/WAL journeys across
both environments. See `docs/python-bindings.md` for scope; configured-extension/
HTTPFS and broader API/platform audits remain. Go now passes all 652 pinned
root-suite cases exactly matching C++ IDs/verdicts on the signed library, with
79 upstream files/loader identity verified. Swift passes fresh 132+identity
cases on both engines, relocated/standalone distribution and four file/WAL
journeys. Native ADBC passes 64 cases/3,040 assertions on each engine with
exact ordered IDs and loader/source verification; feature Clippy passes. Test
hooks remain isolated and shipping default547/0 was restored before harness.
The source8 upstream shell now passes 392/three shared skips on each engine
with the existing SSD lexical-alias fixture; initial nine unquoted-space-path
failures reproduced on C++ and remain preserved. Full768/46PTY differential now
passes with zero unexpected differences and the one native-frame-body exception.
A fresh paired public probe confirms the next real functional gap: CSV/Parquet
EXPORT plans serialize on C++ and return NotImplemented on Rust. Follow
`docs/export-plan-parity.md` and external `export-plan-parity-20261027/before-2-index.json`.
The working implementation now retains CopyInfo/byte-owned generated exported
metadata and a single n-ary logical UNION. Signed generator/wire checks and
workspace Clippy pass; source4 (913 files/912 inputs) SDK build is active. Runtime
SDK/public C++ plan equality and broader current-source gates remain pending.
Final acceptance remains open. Full final gates/performance remain open.

## Current integrated checkpoint and active full corpus (2026-10-27)

[Current-source verification](current-source-verification.md) is the consolidated index.
Source 5 has 908 verified build inputs. Current SDK15, C API155, ADBC64, Go652,
Swift132+identity, both complete Python fast matrices, full shell and the scalar/Swift/
15-column Python persistence-WAL cohorts pass their scoped gates. Native ADBC matches
C++64/3,040; its shipping build is restored with 547 exports and zero test hooks.
The full current 4,870-file SQL run is now accepted: 4,781 pass, 15 existing documented
failures, 74 exact C++ skips, no crashes/timeouts and zero ratchet regressions. Every verdict
is unchanged; only a generated worker-directory path differs in one failure payload,
verified by an exact two-occurrence mapping. Source/fixture/image identities verify.
Coupled performance measurement has started; acceptance remains pending.
Broader contract audits and explicit exceptions remain required. Do not mark the goal
complete from the completed component/client gates. External index:
`import-preprocessing-20261027/verification-checkpoint-2.json`.

## Latest import/preprocessing component checkpoint (2026-10-27)

The working implementation now expands actual import/PRAGMA statements with C++ transaction
wrapping and invalidation, and reads export files through local or registered filesystems
without losing path/name bytes. Runtime rollback, policy setting/reset and validated config
snapshot lifetimes are implemented. Workspace/all-target Clippy passes; all 15 signed SDK
cases pass (six import/preprocessing and nine registered storage), including raw-byte names
and implicit/explicit failure atomicity. Source 4 has 908 verified inputs in a complete
909-entry overlay. See [statement preprocessing evidence](statement-preprocessing-parity.md).

The second signed shipping refresh matches C++ in all five public extraction contexts
and all seven step-by-step prepare/execute journeys. Full C API passes 30 files/155 cases/
744,074 assertions. The fresh signed Python wheel matches all 14 local/registered-memory
import journeys and two ADBC import controls literally in Arrow 19/21; both complete fast
suites retain exact C++ IDs/verdicts/skip reasons (3,241/3,492 records). Both installed
Python/ADBC file handoffs pass with one Rust image each; all 908 source hashes verify.
Broader current-source regression and final release gates still remain. The
broader final corpus/shell/selected-client/ADBC/storage-WAL and coupled performance gates
remain open. No cache policy changed.

## Current next functional gap (2026-10-27)

The expanded signed current-core SQL cohort is verified: 785 exact files, 767 passes,
two existing failures, 16 exact C++ skips, no crashes/timeouts, and every verdict unchanged.
Source, images and complete SQL/data fixtures verify stable. Go 652/C API 155 and the four
native scalar checkpoint/WAL journeys below remain current for this source.

A fresh paired C API probe verifies an open import-extraction gap: one-table imports expose
four statements on C++ versus one on Rust; chained/repeated imports are 6/8 versus 3/2,
and active transactions also differ. Identical schema/load/CSV fixtures and native image
identities are preserved under `extension-overloads-20261026/import-extract-before-1-*`.
Port actual preprocessing, transaction wrappers/invalidation and import file expansion,
preserving byte-valued paths and checking registered-backend access and rollback. This
is next functional work; later numeric dependency/registration-order audits remain separate.
No final release/client/corpus/storage/performance completion is claimed.

## Latest catalog component checkpoint (2026-10-26)

The working tree now registers 214 typed extension overloads across 42 real scalar sets
before ordinary built-ins, with provider loading and delegation at bind time. Ordinary
attached catalogs expose their real provisional identity during initialization, followed
by once-only registered identity assignment. No numeric offsets or dummy objects were
introduced. All 18 signed catalog unit tests and three signed SDK tests pass; three
independent main databases expose the frozen C++ identity 20624, real date/list calls work,
and lazy ICU loading preserves timezone behavior. Workspace/all-target Clippy passes.

The new shipping images are signed and immutable. Fresh public probes confirm main
20624/schema20622 on three instances and all 2,953 function name/type rows. Go 652 cases,
C API 30 files/155 cases/743,370 assertions and four native scalar checkpoint/WAL journeys
pass on the selected image. The shell PRAGMA database_list case now matches literally;
its obsolete OID waiver is being removed. Other identities still differ, including the
temporary catalog and dependency-created entries. Prior full SQL/shell and Python/Swift
checkpoints below predate this stage.
Later dependency/merge lifecycles and final SQL/shell/selected-client/ADBC/storage-WAL/
coupled-performance gates remain open. See [catalog evidence](catalog-oid-parity.md) and
external `extension-overloads-20261026/{catalog-verification-1.json,sdk-verification-3.json}`.

## Latest main-context native checkpoint (2026-10-26)

Main startup now uses its actual connection, transaction and file-opener context, fixing
main-file disabled-filesystem commit rejection/rollback. Startup rejects nine runtime-only
settings as C++ does; opaque snapshots preserve validated allowlists separately from
instance manager state. Startup external-access restrictions allow only the explicit
main database and companion paths, preserving the C++ behavior.

The current signed build passes 35 SDK regressions, all 652 Go cases and the C API suite's
30 files/155 cases/704,678 assertions. Eleven startup and three database-policy controls,
plus the existing 49 startup controls, match C++. The targeted 589-file SQL cohort retains
every prior verdict: 571 pass, two existing failures, 16 exact C++ skips, no crashes/timeouts.
Four native checkpoint/nonempty-WAL journeys and 392 upstream shell tests pass (three
shared skips). All 903 source inputs and complete frozen SQL/data fixtures remain stable.
See [main-context evidence](catalog-oid-parity.md).

The full shell differential also passes all 768 cases, including 46 PTY sessions, with
zero unexpected differences and the same two documented differences. This is a scoped
checkpoint. The fresh signed Python wheel now matches the complete fast suites on both
Arrow 19 (3,241 records) and Arrow 21 (3,492), including case IDs/verdicts/skip reasons.
All 18 startup/policy controls match C++ in each environment and both installed Python/ADBC
file journeys pass with one Rust image. See [Python evidence](python-bindings.md).
Swift packages predate this stage. Final full-corpus/client/ADBC/storage/WAL and coupled
performance gates remain open;
remaining catalog identity/dependency lifecycles are not waived.

## Latest restart checkpoint (2026-10-26)

Configuration and client-session snapshots now preserve registered extension metadata,
global values, local overrides and search paths separately. Global RESET reaches
untouched/new connections, and NULL temp_directory exposes the disabled physical path.
Four signed SDK regressions pass; both exact frozen corpus regressions pass. The wider
421-file restart/settings/storage cohort retains every prior verdict. Current native
controls pass Go 652 cases, C API 30 files/155 cases/748,474 assertions, 49 startup cases,
and four bidirectional checkpoint/nonempty-WAL journeys. The 95 nullable-settings steps
retain 90 literal matches and five differences limited to native frame bodies.

Current shell verification passes 392 upstream tests with three shared skips, plus
768 differential cases/46 PTY with zero unexpected and two documented differences.
The new complete signed 4,870-file SQL corpus passes its scoped acceptance gate:
**4,781 pass, 15 existing documented failures, 74 exact shared skips, no crashes/timeouts**.
All verdicts match the prior accepted run, with zero ratchet regressions across 4,855
entries. Source, archived overlay, fixtures, reference and signed-runner identities verify
unchanged. Both earlier regressions pass. The pre-fix 4,779-pass run remains a preserved
counterexample, separate from this accepted checkpoint. See [restart evidence](catalog-oid-parity.md) and external
`shell-final-gaps-20261025/{restart-state-verification-1.json,full-corpus-restart-1/}`.

Python/Swift package results below predate this core checkpoint. Final selected-client,
ADBC, signed release, storage/WAL and coupled speed/memory acceptance remain open.
The remaining catalog identity and registered-filesystem database storage audits also
remain open. Historical checkpoint sections below retain their original scope.

## Current catalog startup work

Instance-owned OID allocation, lazy default entries and actual MVCC version-node IDs
are implemented in the working tree. Main database registration now follows storage
initialization; ordinary static extensions load after main attachment, with configured
extension options loaded when needed. The signed static-extension checkpoint passes
17 SDK tests, 652 Go cases and 155 C API cases across 30 files, plus workspace Clippy.

The next source stage separates the frozen 153 built-in and 367 core_functions
definitions, preserving source order and shared overloads. Its signed native image
passes all 652 Go cases, 155 C API cases and four bidirectional scalar-expression
checkpoint/WAL journeys. Workspace checking and Clippy pass. Expanded SDK persistence
and settings tests pass 17/17 on signed executables. This is staged evidence, not final full-source
acceptance: initial database OIDs are 20530 versus C++ 20624, with real placeholder,
collation and dependency entry lifecycles still to audit. See
[catalog evidence](catalog-oid-parity.md) and external
`shell-final-gaps-20261025/oid-core-registration-storage-1/summary.json`.

The complete 4870-file corpus checkpoint below predates these catalog changes.
Final signed SQL-corpus, shell, C API/ADBC, Python, Go, Swift, storage/WAL and coupled
speed/memory measurements remain open. Preserve the uncached lower-memory baseline
and report query outliers separately.

## Latest Go/core checkpoint

Pinned Go v2.10506.0 root suite with Arrow passes652/652on both Rust and frozen CPP,
with matching IDs/verdicts and the selected signed Rust image verified. Startup config,
access-mode readback, external-thread validation, prepared checkpoint execution/profiling/
pending errors, and comparison retry errors were corrected. Scoped public controls:
27startup,6thread,4checkpoint lifecycle cases match;547native exports remain available.
See `docs/go-bindings.md` and `.context/artifacts/go-client-20261025/verification-checkpoint-1.json`.
The signed SDK client-settings5/5and persistence10/10tests now pass; workspace all-target
Clippy passed. Current signed native image2also passes CAPI30files/155cases/749820assertions
and Go652/652again. Receipt: go-client-20261025/verification-checkpoint-3.json. CLI/Slt rebuild
completed and signed. Current shell passes392upstream tests/3same skips and full768-case
differential (46PTY) with0unexpected/2known open gaps. Fresh full4870corpus run5now passes the scoped gate:
4781pass/15same documented failures/74exactCPPskips,4855ratchet entries/0regressions, every
verdict unchanged and source/fixture/binary/archive/reference hashes stable. Evidence:
go-client-20261025/full-corpus-5/{terminal-summary.json,post-verification.json}. Earlier full
corpus4, Python6, shell11 and Swift verification predate these core changes and require
refresh. Python, Go, Swift, preserved C API/ADBC and final coupled performance acceptance
remain the goal; no full-table cache was added.

## Current Python and Swift package refresh

Python current signed wheel native SHAced8441f… matches both new Arrow19/21environments.
Both complete fast matrices match CPPexactly with zero failures (3241/3492records),336
Decimal outcomes,385exports,7stubs,strict typing and4current15columnfile/WAL journeys pass.
Receipt: python-core-refresh-20261025/verification-7.json. Swift current library2passes
132upstream+1identity case with exactCPPIDs, relative XCFramework/relocated/standalone
consumer and4cross-enginefile/WAL journeys. Receipt: swift-client-20261025/current-verification-2.json.
Broader client/backend/platform gates and final coupled performance acceptance remain open.

## Latest Swift package checkpoint

Relative Cduckdb XCFramework packaging and a separate relocated SwiftPM consumer now
pass on macOSarm64, with only the Rust framework loaded. A standalone copied executable/
framework also passes. Prepared/appender/rollback/file/result-ownership checks and all
four bidirectional checkpoint/nonempty-WAL handoffs with frozen C++ pass. Source/library/
package hashes and signatures remain verified; snapshots precede replay. Evidence index:
`.context/artifacts/swift-client-20261025/sdk-verification-1/index.json`.
See `docs/swift-bindings.md` for scope: broader API/platform/WAL and published SDK gates
remain open. No core cache or performance-policy change; final coupled timing/RSS and
individual-query acceptance remain pending.

## Ground rules (from the owner)

- **One task and one build or test workload at a time** (owner, 2026-10-22). Do not
  launch subagents or overlap builds, conformance runs and benchmarks. Use `-j 1` for
  Cargo, `--jobs 1` for test runners, and low process priority (`nice -n 10`).
- **Only one full corpus run at a time** on the machine
  (`ps -eo pid,etime,command | grep "slt run"`), and never rebuild `target/release/slt` in
  the same target directory while a full run uses it (the harness launches it per file).
- **Every built binary must be signed** with `scripts/sign.sh <binary>` (the rustdb-dev
  identity) before it runs, or it cannot access the external drive: `target/release/slt`,
  `target/release/rustdb`, `target/release/libduckdb.dylib`, test executables. Re-sign
  after every build.
- Big files on the external SSD: `/Volumes/amirs ssd/ai context/conductor/duckdb-rust/`
  (`targets/<name>`, `bench-data`, `logs/<name>`, `tmp`); `target` in this workspace is a
  symlink to `targets/ottawa`. Agents use `CARGO_TARGET_DIR=.../targets/<name>` plus
  `ln -sfn "$CARGO_TARGET_DIR" target` in their worktree.
- Subagents use model "opus". Commit messages end with the Co-Authored-By line; docs
  changes go in their own commit before the code.

## Swift current-host client checkpoint (2026-10-25)

Frozen Swift wrapper's complete132upstream cases pass on both CPPandRust, plus one
separate identity case with identical case IDs. In-process evidence confirms only the
selected signed Rust library is loaded. Dedicated test fixtures use a documented
path-only helper adaptation with all assertions unchanged. [Swift evidence](swift-bindings.md)
records preserved controls and limits: portable SDK distribution, broader client/API/
platform/storage journeys and other selected clients remain open. Whole goal is active.

## Fresh current-core corpus acceptance (2026-10-25)

Signed runner4 completed all4870frozen files:4781pass/15existing documented design
failures/74exact shared skips, no crashes/timeouts,4855ratchet entries with0regressions.
Runner/source/archive/reference/ratchet/fixture hashes remain unchanged. This is a
fresh complete current-core run, separate from the older corpus3snapshot. Evidence:
`scalar-release-20261025/full-corpus-4/terminal-summary.json` on the SSD and
[verification details](scalar-release-verification.md). Broader client/storage/WAL and
final coupled performance acceptance remain open. Swift controls/tooling are prepared;
actual Swift build/tests have not yet established parity.

## Current Python checkpoint (2026-10-25)

Signed wheel6 closes the three remaining fast-suite Decimal failures. Both Arrow19/21
complete fast suites match frozen CPPnodes/verdicts with zero failures;336focused
Decimal outcomes, runtime385exports, exact stubs and strict typing checks pass. Four
current15column checkpoint/nonempty WAL/receiver-write/writer-readback journeys pass.
See [Python Decimal verification](python-decimal-parity.md) and SSD
`shell-argv-20261025/python-validation-6.json`. Other documented reference/client/
environment/storage/performance gates remain open; this is not whole-port completion.

Core2CAPI30files/155cases/752694assertions and CLI11full768/46PTY/392upstream tests,
15+4signedunits/seven byte guards remain current for their unchanged compiled code.
Fresh corpus4now verifies current core; prior full-corpus3still denotes its older snapshot.

## Current core progress checkpoint (2026-10-25)

Core progress now preserves distinct unknown/started states, publishes0percent row
counters, accounts for the collector pull pipeline, and retains only scalar metadata
after partial close until the next preparation. Three signed SDK regressions and12
public C API lifecycle paths pass;547exports are unchanged and actual function images
are verified. [Progress evidence and limits](query-progress-parity.md) records raw
scheduler counts separately and the supported stored-table terminal fixture.

Signed CLI11 passes392upstream shell tests/3existing skips and retains all seven
native-byte guard probes' prior case/verdict sets. Six supported progress display /
cancel/reuse journeys pass fixed frame checks; timing-dependent full streams/counts
remain recorded separately. Full768case/46PTYdifferential is currently running.
`current-checkpoint-11.json` on the SSD indexes the source/image identities and gates.

Earlier CLI9/wheel4/full-corpus3 sections below describe prior core snapshots. Fresh
Python/native C API suite/core corpus/storageWAL/performance and all selected client
acceptance remain open. No table cache or fixed progress delay was introduced.

## Latest color/pager checkpoint (2026-10-25)

CLI7 closes all50measured color/pager byte mismatches:110/110default and2,915/2,915
exhaustive exact. Twelve real pager PTY journeys now match C++ (previously6/12),
including raw command/environment transport and return to stdout. Shell392pass/3skips,
15signed units and13affected differential cases/4PTYpass. The earlier full768/46PTY
result belongs to CLI6. Shared Python rendering source is unchanged from verified
wheel4. See [color/pager evidence](shell-ui-byte-parity.md) and SSD index
`shell-argv-20261025/ui-verification-1.json`. Remaining goal gates stay open.

## Latest shell/shared-renderer checkpoint (2026-10-25)

Signed CLI6 closes62of66settings-byte mismatches, with4raw Stack Trace differences
still open; exhaustive settings5,296/5,300exact. Shell392pass/3skips and full768case
/46PTYdifferential have no new differences; both known diagnostic/OID gaps remain.
Fresh signed Python wheel4 retains all prior fast-suite verdicts in Arrow19/21,
including three held Decimal failures. See [native shell evidence](shell-argv-parity.md)
and SSD indexes `shell-argv-20261025/{settings-verification-1,python-validation-4}.json`.
This is a scoped frontend/shared-renderer checkpoint; broader clients, current core,
storage/WAL and final coupled speed-memory acceptance remain open.

## Current release verification (2026-10-25)

Signed release3 completes the corrections found by the first new full corpus.
All seven affected files now pass on Rust and C++ through the corrected test adapter,
including the real disk-space requirement. Signed component tests pass126cases.
Workspace/all-target Clippy passes with warnings denied.

The exact preserved library passes all30 C API files (155cases /772,976assertions).
Runtime loader traces from every test executable prove the selected image; its SHA
stays unchanged. All547 shipping DuckDB exports are retained, without test bridges.
The shell passes392upstream tests /three identical skips; all395IDs/verdicts match C++.
Full differential: zero unexpected /768cases, including46PTY, with three known gaps
still OPEN (internal-error stack traces, database OIDs, invalid-UTF8 argv). The stale
stdin-Latin1 known marker is removed and its unchanged case passes strictly.

The fresh complete corpus on signed-images-3 is now TERMINAL: **4,781pass /15accepted
design failures /74sharedskips**, zero crashes/timeouts. Exact4,870-file coverage and
all74skip reasons match the frozen C++ reference. Ratchet:4,855listed /zero regressions
/zero newlypassing. All4,870test and1,522data hashes remain unchanged after the run.
Evidence: `.context/artifacts/scalar-release-20261025/release-verification-5.json` and
`full-corpus-3/terminal-summary.json`. This is a current-source SQL corpus gate, not
whole-port/client/storage/performance completion.

Native argv/state/rendering byte carriers are now implemented and measured. The
corrected shared renderer is verified in the signed Python wheel:32NULL/36width cases
match exactly; both fast dependency matrices retain exact previous node/verdict sets,
all385runtime exports and seven frozen stub files, plus installed strict typing checks.
Three held Decimal assertions and the string-columns reference discrepancy remain open.
The updated signed CLI passes392tests/three shared skips. Its expanded8,745caseprobe
has7,813exact matches,666trace-format mismatches and266hostfixture errors; raw mismatches
are not waived. Full768caseinteractive differential for the updated CLI is LIVE.
See `.context/artifacts/shell-argv-20261025/verification-checkpoint-4.json` and
[argv verification](shell-argv-parity.md). This source follows the corpus-accepted
snapshot; final current-core/version/WAL and broader client/performance gates remain.

The preceding full-corpus-1 remains4,774pass /21fail /75skip with seven ratchet
regressions; the corrected full-corpus-3 now passes the ratchet.
See [release checkpoint](scalar-release-verification.md). Broader Python and all
selected clients, storage/WAL matrices and documented final coupled speed-memory /
per-query acceptance remain OPEN. Preserve the lower-memory scan baseline.

## Current source integration (2026-10-24)

The checkout still has an **uncommitted native-byte migration**, but the **entire
workspace now compiles across all targets** (`capi-native-final-workspace-check-7`).
The check used one worker and keep-going; its terminal build-finished record is success.
Compilation is an integration gate, not final functionality or release acceptance.

The rebuilt Rust C API passes the existing upstream 30-file harness (155 test cases,
795,736 assertions; existing C++-internal test exclusions remain). All 8,735 native C ABI
outcomes match across query/result names, prepared parameter identities/execution,
STRUCT names, UNION names and aliases. A further seven-name C journey, including a real
C table callback, passes against both libraries. All 546 frozen duckdb.h functions are
exported, along with duckdb_adbc_init. The separate ENUM accessor
audit finds 1,613 matching returns and 134 C++-exception/Rust-return gaps. Do not claim
complete native C API correctness or ADBC/client completion.

C API/planner all-target Clippy with warnings denied and codegen pass; the prepared-name
panic fix has two signed release regression tests. Shell all-target Clippy and 15 signed
current-source tests pass at the preceding snapshot. The canonical shell differential
suite reports 0 unexpected/768 cases (three existing known) before the final width
correction; the corrected binary passes 154 native metadata cases. Two-way checkpoint
plus nonempty WAL replay passes for the recorded INTEGER/VARCHAR/NULL/Unicode scenario.
These remain scoped evidence, not full final shell/corpus/storage/WAL acceptance.

ADBC exports the frozen 1.0/1.1 initializer with all 54 assigned callbacks. The complete
64-case frozen upstream suite now passes on both engines with 3,040 assertions each.
The adapted suite retains every case/assertion and uses actual native APIs. Its Rust
run has no C++ DuckDB fallback; selected-image checks pass. Three opt-in test bridge
functions exist only in the separate test dylib. The restored/signed shipping library
still exposes 547 duckdb_ symbols and no test bridge.

The first Rust suite run passed 63/64: dynamic PIVOT's MULTI wrapper reached preparation.
Shared connection preprocessing now unpacks its enum creation + SELECT like C++.
Two signed runtime regressions (including invalid-UTF8 identifiers) and a maintained
public C probe on both shipping libraries pass. All 30 shipping C API files pass (155
cases/706,158 assertions this run); 13 signed C API unit tests pass. Default/test-feature
Clippy and workspace/all-target checking pass. Non-SELECT multi/pragma preprocessing
and transaction-policy extraction still need a broader core audit.

Earlier ADBC evidence includes seven public ABI families, cancellation/recovery,
12 real Python ADBC comparisons and 13 dense Arrow metadata comparisons; only verified
own build-version labels were normalized in those comparisons. Python ADBC validation
is not the DuckDB Python API/package. Required Python, Go and Swift clients, preserved C API/ADBC,
native/type/fuzz/package matrices, ENUM semantics and final unit/corpus/shell/storage/
WAL/performance gates remain required. See `docs/adbc.md` and external
`adbc-upstream-checkpoint.json`. The uncached lower-memory policy is unchanged.

The subsequent signed release C API checkpoint fixes result Arrow settings snapshots:
the public ABI journey matches C++ in21/21 cases versus12 old-library mismatches.
All30 upstream C API files pass155cases/778,832assertions; affected C++ controls and
warnings-denied Clippy pass. Failed-result options used for schema conversion expose
a separate unaccepted C++ INTERNAL/Rust-success discrepancy, retained explicitly.
Bounded coupled timing/RSS samples and both signed libraries are preserved under
capi-arrow-snapshot-20261025/. See `docs/capi-arrow-options.md`; this is scoped C API
evidence, not completion of other clients or final release acceptance.

Python binding work now has a pinned 1.5.6 source/API inventory (414 native surfaces)
and a real PyO3 package in crates/python + python/. The signed initial release wheel
installs and passes seven upstream tests. The current development wheel includes later
conversion/lifecycle corrections, native AST relations, bounded NumPy/Pandas output,
dataframe chunks, native Arrow interchange, registration/frame scans and direct native
Pandas/NumPy array scanning. Shallow dataframe copies preserve names and live-array
semantics; numeric chunks copy to vectors without whole-row snapshots or Arrow conversion.
External scan dependencies are copied with AST references and held by bound scans;
the lookup registry is weak. Native connection ownership is shared with transferred
readers, so they survive Python connection closure. It matches 49/51 Pandas, 30/30 reader, 32/32 input,
42/42 foundation, 30/30 relation, 36/36 joins/writes, 64/64 expression
and 75/76 host C++ outcomes. A fourth unaccepted case is string `render_mode="columns"`: C++
prints rows (its converter leaves a dangling pointer), while Rust prints columns.
Integer/enum column-mode rendering matches. One Arrow setting-change and two decimal cases are
unaccepted discrepancies: C++ emits empty text, drops a positive decimal exponent or
loses an infinity sign where Rust preserves the represented value. Raw evidence is
retained. Metadata binding preserves existing streams
and transactions, and relations retain their Python owner. The wider unmodified
101-test DB-API/cursor/type cohort now passes 101/101 on both engines with zero skips.
The full dataframe/join/query/create/insert journey passes. Native from_df/query_df
and NumPy input exist. The selected host cohort passes 37/37 on both engines, while
the broader object/analyzer cohort passes 79/81 versus C++81/81. Nested MAP promotion and typed STRUCT shape checks now pass; only the two decimal discrepancies remain in that cohort. The six-file Arrow cohort
passes 41/41 on both engines. Reader checks include cancellation/recovery, early release,
cross-connection scanning and an actual background thread. First-batch memory stays
bounded when declared row count grows from 1M to 100M; these development-wheel
measurements are not final release performance acceptance. A numeric input optimization
reduced the 1M-row scan from 85 ms to 6.8 ms at similar peak RSS; C++ took 3.3 ms.
Keep this individual development-wheel slowdown visible; do not use a suite average
or extra caching to declare performance acceptance. All nine
dataframe-chunk tests pass. The seven-file relation/join/expression cohort now collects
all 123 cases: Rust passes 123/skips 0, matching C++. The 50 formerly blocked
cases run. Native expression construction, immutable operators, cases/lambdas, column
attributes, type projection and EXPLAIN work; all 51 expression-only cases pass. Native/Arrow UDFs now pass all seven frozen
files: 559 passed, one existing xfail, with 26 focused C++ outcomes matching. Values/insertion, describe and update match 30, 14 and 23 focused C++ outcomes.
CSV read/write now pass 98 upstream cases plus one existing skip and 56 focused
outcomes (generated URI identifiers only normalized, raw errors retained). Native
snapshots use weak registered names and explicit relation ownership; native COPY writes
the original query. The CSV microbenchmarks retain a 1M-row slowdown and higher
whole-process peak despite lower file-like query increments; these are development
measurements, not release acceptance. Remaining gaps include other file formats/filesystems, closed-owner API coverage and argument-error details. All failures remain
recorded. No full Python parity or performance claim.
Relation show/str/repr share the native shell box renderer; 18/19 display outcomes
match, including cache/fetch independence. Nine signed catalog tests cover transactional
internal UDF removal and ordinary-drop protection. Parquet read/write now pass 57/57 primary cases; the broader four-file cohort is
59/60 on both engines with a shared timestamp-unit assertion failure. Fifty scoped
Parquet comparisons and 19 call diagnostics match (documented nondeterminism only
normalized, raw errors retained). Native function/cache tests pass 37/37 signed.
Type constructors/metadata and recursive target conversion now pass 34/34 upstream
cases and 84/84 focused outcomes. Python UNION conversion chooses the first exact or
convertible member, while SQL CAST keeps its ambiguity errors; five SQL controls match.
Two signed SDK tests verify native type-name lookup during streaming, failed lookups,
uncommitted enum types and rollback. Python/SDK Clippy and whole-workspace checks pass.
Default/explicit connection and catalog-name type coverage still need broader review.
Profiling APIs and auxiliary Python modules are now implemented/packaged. Two profiler
cases and 37 functional comparisons match; raw timing/resource metrics are retained.
Streaming EOF now flushes executor metrics before query termination; planner estimates
are included. Four signed SDK stream/type tests pass. Both packages collect 3212 fast
cases without collection errors; nine shared dependency/version file skips remain.
This is collection, not a full execution pass. All 3212 case node IDs match. Spark
runs 294 cases on both engines: 289 pass/4 existing skips/1 existing xfail. Native
read_json is implemented with all frozen options and native file-like/range/compression
support. JSON matches105/109 isolated outcomes; four overflow/file-like cases retain
unstable C++ callback errors and one abort, with safe Rust exceptions. This is an eighth
unaccepted discrepancy category. Eleven signed JSON tests pass, three timing probes
remain ignored. Bounded scratch reads reduce the 1M-row local JSON peak from about104MB
to59–60MB; local/prefix speed outliers remain visible. No table cache is added.
Previous JSON evidence is python-json-20261024/python-json-checkpoint.json; current
profiling/package evidence follows. Unnamed row STRUCT conversion is fixed;
18 typed row/NumPy/Pandas outcomes match without conflating container types.
Current profile/package evidence is
python-profile-20261024/python-profile-checkpoint.json and python-collection-20261024.
Polars now passes 58 cases with 2 existing version skips on both engines. Replacement
scans/dependency ownership pass 68/68 on both, closing 26 Rust failures. Relation-only
shared-binder capture retains external calls before CTE/scalar-subquery ASTs are
consumed. Sixteen scoped Python cohorts run 1681 cases:1668 pass/3 unchanged failures/
10 skip-or-xfail, not a full-suite pass. Focused Polars outcomes match 73/74; zero-batch
C++ memory runaway versus Rust bounded error is a ninth unaccepted discrepancy.
Same-connection lazy self-join concurrency remains unresolved (25/26 composed matches).
The 1M eager Polars conversion is a separate development outlier at roughly 2.2–2.6×
C++ elapsed time and 9–10 MB additional peak. No table cache added. Evidence is
python-polars-20261024/python-polars-checkpoint.json; earlier JSON/source controls remain.
A further explicit/default connection/result/value cohort now passes 126/126 on both
engines, closing 9 Rust failures. Module df overloads, aggregate/limit helpers, closed
Arrow results, BIT byte text, float/decimal rejection, NaN and datetime precision/
timezone conversion now match 56 focused outcomes; 84 type outcomes still match.
Seventeen development-wheel cohorts run 1807 cases: 1794 pass/3 unchanged failures/
10 skip-or-xfail, not a full-suite pass. Current Clippy/workspace checks pass.
Latest source/wheel evidence is python-runtime-20261025/python-runtime-checkpoint.json;
Polars performance/concurrency and all final acceptance gates remain open.
Native dataframe append and nonblocking closed-handle interrupt/progress checks now
pass the 41-case upstream threading/lifecycle/default-append cohort on both engines;
52 focused append outcomes match. The 18-cohort current run is 1848 total: 1835 pass/
3 unchanged failures/10 skip-or-xfail. Cross-engine Python append/checkpoint and
crash-left 999-byte WAL replay/read-write/readback pass in both directions over 15 columns,
including nested types, BIT and ENUM; pre-recovery files and hashes are retained.
The larger 100-repeat Polars audit finds 22 incorrect C++ results across 200 shared-context
runs, alongside varied closed-stream/pending errors; both engines pass all independent
and sequential controls. This is a tenth unaccepted category, not an accepted skip.
No stream-locking or table-cache workaround is added. Append 1M remains a separate
development speed outlier at 5.84–5.88 ms vs C++ 3.04–3.72 ms, with roughly 2–3 MB extra peak.
Coverage reconciliation leaves 1372 collected cases in 131 files outside current cohorts,
plus the missing-dependency/platform matrix. Latest evidence is
python-streams-20261025/python-streams-checkpoint.json. Final gates stay open.
Parsed statement objects, native discovery/load/install wrappers and connection-option
validation close six more failures: the complete connection API file now passes 48/48
on both engines; 131 focused outcomes match. Statement ASTs are retained natively;
batch execution prepares once and preserves last results/generator error ordering.
Eight signed SDK metadata/type/profile tests pass, including stream/rollback and
external-access checks. Eight bidirectional enum-pickle journeys over protocols 2–5
pass; C++ protocols 0/1 abort while Rust returns safely, an eleventh unaccepted category.
Current 19 cohorts run 1895 cases: 1882 pass/3 unchanged failures/10 skip-or-xfail. Clippy and
workspace/all-target checks pass. 1325 collected cases in 130 files remain outside these
cohorts, plus missing-dependency/platform matrices. Result-checked 1000-operation
microbenchmarks retain coupled time/RSS; they are not final release acceptance.
Latest evidence: python-connection-20261025/python-connection-checkpoint.json.
All-types 205/205 and timedelta/Arrow offsets 342/342 now pass on both engines. Native
Arrow producer projection/filtering closes five dictionary/pushdown failures; the
cohort matches C++ 155 pass/2 existing skips/2existing xfails. Four missing Arrow warning/
alias cases are fixed; Polars pushdown/refeed/deprecation pass 72/72. Correct fallback
column mapping, supported-filter gates, retained factory ownership and real producer
scanning are implemented; an excluded invalid-Parquet partition proves actual pruning.
Twenty focused producer journeys match. Current 23 cohorts run 2673 cases: 2656 pass/
3 unchanged failures/14 skip-or-xfail. 17 signed Arrow/SDK tests and Clippy/workspace checks
pass. 547 collected cases in 122 files remain, plus environment/version/platform gates.
Coupled Arrow microbenchmarks retain a slower first dataset sample and all RSS/time;
no result/table cache is added. Latest evidence:
python-all-types-20261025/python-all-types-checkpoint.json. Final gates remain open.
Native filesystem registration/streaming I/O and recursive VARIANT output close 40 more
failures. The protocol cohort matches C++ 65 pass/1 existing skip/3 existing xfails;
85 focused VARIANT outcomes match, filesystem 15/16 with a retained C++ temporary-URI
overwrite defect (twelfth unaccepted category). Native format reads/writes, globbing,
partitioned COPY and atomic positional callbacks are implemented without file snapshots.
Known-size uncompressed UTF-8 CSV buffer allocation is bounded by remaining file bytes,
removing a measured 28 MB small-file peak outlier; compressed/transcoded paths still pass.
Current 24 cohorts run 2742 cases: 2721 pass/3 unchanged failures/18 skip-or-xfail. 478 collected
cases in 117 files plus environment/platform/package/client gates remain. Latest evidence:
python-protocols-20261025/python-protocols-checkpoint.json. Arbitrary registered-backend
database storage and final core/shell/WAL/release/performance acceptance remain open.
Native GEOMETRY WKB host output and memoryview BLOB input close six scalar failures.
The complete scalar/SQLite cohort is C++ 79/79 and Rust 78/79, retaining the existing
positive-decimal-exponent discrepancy. Focused scalar journeys match 35/36: C++ ignores
memoryview strides and returns incorrect logical bytes; Rust honors them. This is the
thirteenth unaccepted category. Current 25 nonoverlapping cohorts run 2815 cases:
2793 pass/four held failure assertions/18 skip-or-xfail, with no collection errors.
The positive-exponent category is asserted in two cohorts. 405 collected cases in
104 files remain, plus environment/platform/package/client gates. Python Clippy and
workspace checks pass. Latest signed development wheel/source snapshot evidence:
python-scalars-20261025/python-scalars-checkpoint.json. Cache and performance policy
are unchanged; full final verification and documented performance acceptance remain open.
The remaining 31-file Pandas cohort now matches C++ 130 pass/one existing version skip,
closing 17 failures. Recursive NumPy object inference preserves MAP entries, typed
Value accepts type hints with C++ list/array inference, Arrow strings avoid deprecated
storage access, replacement errors keep their native classes, and empty relation ENUM
categories are retained while connection behavior stays distinct. New focused boundary
checks match 31/31. Direct UTF-8 chunk copies and singleton NULL checks reduce the
one-million-row string-scan time by about 52%/40% without materially raising memory.
The remaining 1.9×/2.0× slowdown (Rust dev versus C++ release) stays an individual open
outlier; see performance-acceptance.md. Current 26 cohorts run 2946 cases: 2923 pass,
four held failure assertions, 19 skip/xfail. 274 collected cases in 73 files remain.
Latest evidence: python-pandas-remaining-20261025/python-pandas-remaining-checkpoint.json.
The next Arrow/API cohorts close 13 Rust-only failures, including a keyboard-interrupt
timeout. Arrow matches 77 pass/two existing skips. API matches 86 pass/one shared
UTC-assuming timezone assertion/one existing xfail; explicit UTC controls pass 87/one
xfail on both engines. Native pending tasks poll Python signals and preserve cleanup;
all four warmed cancellation/reuse journeys match. BIGNUM text output, zero-batch reader
ownership/errors, indexing, joins, tuple conversion, missing ExplainType, progress and
startup secret options are corrected. Explain/statement checks match 175/175 and reader
boundaries 92/92. Ten signed SDK tests pass. Final signed development wheel runs 3113
cases: 3086 pass/five held assertions/22 skip-or-xfail, zero collection errors; 107
collected cases in 48 files remain, plus environment/platform/client/final gates.
Python/SDK Clippy and workspace checks pass. Coupled first-batch reads stay bounded at
about 73 MB for 1M/100M sources; the 0.1–0.2 ms latency gap and noisier earlier insert
measurements remain visible. No caching policy changes. Full persistent-secret format
compatibility is not proved by the isolated disabled-read fixture. Latest evidence:
python-arrow-remaining-20261025/python-arrow-remaining-checkpoint.json.
The remaining 48-file fast cohort now matches C++ 100 pass/seven existing skips,
closing five failures in NumPy arrays, Arrow protocol diagnostics and typed JSON errors.
Full unmodified fast-suite runs with pinned dependencies and TZ=UTC now have 3221
JUnit records: C++ 3183 pass/38 skip-or-xfail; final signed Rust development wheel
3180 pass/three held Decimal assertions/38 skip-or-xfail, no collection errors. Passed
counts include one XPASS. All 3212 original collected test IDs are matched to execution
records on both engines; the additional nine records are skipped dependency/version
modules. Seven non-fast files and those dependency/platform matrices remain open.
The package supports direct `_duckdb` import first and adds 49 low-level helper exports;
fresh-process default-owner/query/cursor/metadata/reopen journeys match. Runtime API
audit resolves stub aliases: 362/385 C++ runtime entries exist, 23 remain missing; 29
stub declarations are typing-only. Pinned native `.pyi` files are not yet shipped.
Focused probes are 30/31 raw exact/all31 parsed semantic outcomes, retaining one Binder
JSON key-order gap. A rejected rethrow attempt affected candidate errors; planner SHA
is restored exactly to the preceding source. Python Clippy/workspace checks pass and
cache/performance policy is unchanged. Latest evidence:
python-tail-20261025/python-tail-checkpoint.json. This is not Python/client completion.
The 23 runtime availability gaps are now closed: all385 frozen runtime inventory entries
exist. Shared native type constructors/default and per-connection catalog lookup match
225/225; native byte tokenizer/token enum 298/298; explicit getters/legacy division/
destructor/cursor/reader lifetime 13/13. Separate CPU environments verify actual PyTorch
and TensorFlow conversions 51/51 each; unmodified upstream TF passes, upstream Torch
keeps its existing skip. Original control dependencies are unchanged.
Active queries retain a read-only callback catalog context, released with query end;
12 signed SDK tests pass, including 10001-row streaming lookup and raw-byte type names.
C++ same-connection UDF dtype lookup hangs in an isolated eight-second control; Rust
resolves safely (fourteenth unaccepted reference discrepancy, not accepted/emulated).
An eager-default initialization caused an initial ~4MB increase and was removed; final
before/after runs have similar bounded RSS. Insert-many is ~6% longer, parsed/text similar;
all rounds/results retained, no cache added. Whole fast suite again3180pass/threeheld
Decimalassertions/38skip-xfail, all3212collectedIDs reconciled. Clippy Python/SDK/parser/CSV
and workspace checks pass. Signatures/overloads/lifetimes, stubs, remaining dependency/
platform and seven non-fast files, other clients and final core/shell/storage/WAL/release/
performance acceptance remain open. Latest evidence:
python-type-api-20261025/python-type-api-checkpoint.json.
The following non-fast/default-fixture checkpoint invokes all seven upstream files:
both engines record 71 passes/eight skips across 79 records, including all30 H2O Arrow
cases and the 10M-row materialized fetch. One extension-loading pass is a fixture-unset
no-op; configured extension loading and HTTPFS remain open. All six pinned native
stub files now ship unchanged in a signed wheel, plus a relative-extension forwarding
stub. Installed strict mypy positive clients pass and negative controls reject four
errors each, with provenance confirming installed paths. Runtime code is unchanged
from the preceding Python checkpoint. Evidence: python-nonfast-20261025/, especially
nonfast-comparison.json and wheel-stubs-verified.json. Broader signature/runtime,
dependency/platform, other-client and final acceptance gates remain open.
The following Python wheel now includes the frozen ADBC facade and native initializer
in its own Rust image (547 shipping symbols, no test bridge). All 23 previously skipped
upstream ADBC tests pass on both engines. Sequential file/transaction/UDF-write/reopen
and one-image installed journeys match; live shared-instance access is not asserted
(the initial C++ harness expectation failed). Full fast runs now have 3241 records:
C++ 3206 pass/35 skip-xfail; Rust 3203 pass/the same three held Decimal assertions/
35 skip-xfail, zero collection errors. All 3235 normal cases reconcile: previous
3212 plus 23 ADBC.
Initial incomplete dependency setup errors and corrected final runs are retained.
31 facade declarations resolve on both packages; broader semantics remain partial.
Coupled before/after statement/reader measurements stay bounded; no cache added.
Python/CAPI Clippy and workspace/all-target checks pass. Evidence:
python-adbc-package-20261025/ and `docs/python-adbc-inventory.json`. Other client and
final Python/core/shell/storage/WAL/release/performance gates remain open.
The subsequent PyArrow 21.0.0 matrix keeps the 19.0.1 baseline environments intact.
Both Arrow cohorts pass 886 cases/14 skips/two xfails; run-end coverage is 250 passes/
two existing BIT/UUID skips. Full fast reruns have 3492 records: C++ 3456 pass/36
skip-xfail; Rust 3453 pass/the same three held Decimal assertions/36 skip-xfail,
zero collection errors. All 3487 normal cases reconcile, including 252 newly enabled
run-end IDs. The Parquet7652 module still skips because parquet has no version
attribute; its unchanged class/method AST passes separately on both real engines,
explicitly an adapted journey rather than a pytest pass. First-batch RSS stays bounded
for 1M/100M rows; the 0.45–0.52 ms Rust versus 0.26–0.39 ms C++ latency remains visible.
No engine code or cache change; same signed ADBC wheel. Evidence:
python-arrow21-20261025/. Other dependency/platform and final client/core acceptance
gates remain open.
The next Python helper checkpoint fixes invalid connections being treated as omitted
and valid false-valued connections being replaced by the default. It uses explicit
None selection and frozen diagnostics across 68 module helpers, without changing
runtime algorithms. The 396-case provided-argument cohort now matches C++ completely
(previously zero); the 1872-case boundary cohort and 28-case state/frame/exception
journey also match. These cohorts overlap; do not sum their counts. The final signed
wheel 3 again runs both whole fast matrices: Arrow19 3203 pass/three held/35 skip-xfail;
Arrow21 3453 pass/the same three held/36 skip-xfail, every C++ node covered and no
collection errors. Installed typing positive/negative checks and 385-export audit pass.
Module-helper timings remain around 74–77 ms/1000 calls at ordinary 46–48 MB peaks;
reader prefixes stay bounded around 73 MB. No eager default DB or table cache added.
Evidence: python-root-contract-20261025/. Argument-value conversions and broader
semantics remain partial, alongside the existing client/core/final acceptance gates.
The following byte-alias checkpoint accepts str/bytes/bytearray for connection
sql/query/from_query and relation set_alias, preserving NUL/invalid UTF-8 bytes.
It corrects from_query to keyword-only alias/empty default. The alias matrix improves
20/2670 to 2670/2670; 94 state outcomes, 432 expanded connection cases, 1872 helper
boundaries and 225 constructor outcomes match. Component cohorts overlap; generated
C++ aliases are compared by shape/uniqueness with actual random values retained.
Failed repr diagnostics use C++'s fallback; existing rendered strings remain available
after close, with GIL-free waiting. Actual-type connection checks reject spoofed
__class__. Concurrent render output matches without deadlock, but C++ observes two
callbacks versus one on both previous/current Rust: this discrepancy is retained.
Final signed wheel 4 keeps the full fast counts on both Arrow versions unchanged,
with every C++ node covered and no collection errors; typing/export audits, Python
Clippy and workspace checks pass. Query/alias micro timings remain about 23–26 ms/1000
at ordinary 45–48 MB peaks, reader prefixes around 73 MB, cold samples retained.
Evidence: python-name-contract-20261025/. Table/view and other string boundaries,
broader Python semantics and all existing final/client/core gates remain open.
The next catalog-name checkpoint ports register/unregister/table/view to native byte
names, including direct view AST names and C++'s distinct physical-table versus view
fallback. A new SDK metadata lookup preserves active streams/transactions. Expanded
catalog outcomes match 3993/3993; 18 state checks and two signed SDK tests pass.
Empty-view names return a checked C++-compatible InternalException without assertions.
Decoder exception arguments survive the engine's owned error channel.
Harness correction: old broad hex normalization also masked decoder byte values.
New receipts normalize only actual object addresses; raw old receipts remain, and
strict fresh alias2670/state94 comparisons still match. Full fast counts on both
Arrow versions remain unchanged with every C++ node covered and no collection errors.
Typing/export audits, Python/SDK Clippy and workspace checking pass. Lookup microcosts
remain visible: physical 8.5–8.9 to10.9–11.2 ms/1000; registered-table22–23 to27–28 ms;
direct-view/registration similar, ordinary118–119 MB RSS, prefixes~73 MB. No cache
added. Evidence: python-catalog-names-20261025/, final signed wheel3. Other binding/
core/final acceptance gates remain open.
The following table-function checkpoint fixes byte casting and literal dotted names;
the name/argument matrix improves 35/842 to 842/842. Python scan names/signatures now
match C++ (arrow_scan/arrow_scan_dumb three POINTERs, pandas_scan one POINTER), removing
private scan names from suggestions. Native Arrow producers delegate to the original
bind path; Python producers retain owners. One signed SDK test proves adapter
replacement preserves a running 10001-row stream and affects later binds. A real Arrow
journey matches catalog/output and source lifetime across another connection opening.
Deferred PyO3 decrefs previously retained input until another native call; final EOF/
release cleanup fixes this after dropping locks and avoids shutdown/GC attachment.
Shutdown checks pass. Final signed wheel 3 has unchanged whole fast counts on Arrow 19/
21, no new failures/collection errors and all C++ nodes covered. Typing/export/compiler
checks pass. Table-function 1000 calls 37.0–37.5 ms before/37.7–38.4 after, ordinary
46–48 MB; Arrow scans and bounded 73 MB prefix samples retained. Evidence:
python-function-names-20261025/. Scalar UDF and other string boundaries, other clients
and final core acceptance remain open.
The subsequent scalar-UDF checkpoint migrates ScalarFunction/Set names to native
bytes throughout catalog/binder/display/optimizer/serialization and ports Python
create/remove/FunctionExpression casters. The UDF matrix improves15/804to804/804,
with eight further name/ownership/closed-state matches. Both complete fast matrices
have unchanged counts/no new failures/collection errors/all C++ IDs covered. Workspace
all-target Clippy-Dwarnings passes; seven signed library binaries pass105tests and
two signed raw/NUL scalar regressions pass. Focused cross-engine checkpoint/WAL
checks of generated/default/constraint/index scalar expressions pass in both directions;
the fixture WALs are identical156bytes. Broader storage acceptance remains open.
Scalar/group/UDF paired time/RSS remains similar, cold samples retained, no cache added.
Evidence: python-udf-names-20261025/. Current fresh release CLI/CAPI/slt build is underway
under scalar-release-20261025/; do not treat its start as terminal verification. Broader
core/corpus/shell and selected-client/final performance gates remain open.
Fresh scalar release build 1 completes and its shell/CAPI/slt images are signed and
SHA-preserved under scalar-release-20261025/signed-images/. The rebuilt C API passes
all 30 upstream harness files:155 cases/727632 assertions. Shell pytest required a
harness option-order correction and an SSD lexical tmp_path alias: nine failures also
occurred on C++ because upstream dot commands omit quotes around temp paths. The
fixture adapter delegates original pytest cleanup and changes only the returned path;
test bodies/assertions remain unchanged. C++ then passes392/3skips; Rust391/one real
failure/3skips. Investigation finds FIFO fstat size can describe queued bytes, not
total CSV length. CSV native file capability now uses metadata.is_file() rather than
unconditionally treating a FIFO as seekable. One signed FIFO buffer regression passes,
and the signed corrected DEVELOPMENT shell matches392/3skips. CSV all-target Clippy
passes. Release build 2 with the pipe correction is now active, not yet acceptance;
after terminal/signing rerun release shell/CAPI/differential then one fresh fullcorpus.
Do not rebuild Slt while its corpus is running; preserve earlier images/results.
Previous nested/type evidence: python-nested-20261024/python-nested-checkpoint.json, signed wheel9,
source archive, complete scoped regressions and repeated coupled UDF timings. The
native UDF slowdown remains an individual outlier; a noisy C++ run is retained.
The complete closed-owner relation case now passes after native dataframe-map support
and set-operation owner validation. Map passes 11/11 upstream cases and matches 82/84
focused outcomes; two reference lifetime defects remain unaccepted (unstable numeric
sums and a mapped-view callback crash). Bounded native numeric conversion reduces
1M-row identity mapping from about 60 ms to about 42.5 ms at about 117 MB peak RSS,
versus C++ about 38–39 ms/127 MB. Both engines retain only the latest output frame
for checked measurements; the original failing reference journeys remain preserved.
The source/archive manifest and raw evidence are under python-map-20261024. Remaining
relation APIs, callback persistence/platform behavior and other client gates stay open. Aggregate/window convenience families now pass 108 upstream cases with one existing
skip; 79/81 focused outcomes match. A fifth unaccepted discrepancy is C++
RTrim removing trailing UTF-8 bytes and sometimes aggregating the wrong column.
Rust preserves the identifier. Grouping/window microbenchmarks retain individual
slowdowns and lower peaks; direct SQL reproduces them. Root identity checks show the Rust extension as the only loaded DuckDB engine. Native
Clippy and workspace/all-target checking pass. Full relation/expression APIs, remaining UDF overload/annotation/concurrency coverage,
full native Pandas/NumPy semantics, frame/protocol/pushdown and remaining interchange and
type/platform/package tests remain open. See docs/python-bindings.md and external
python-aggregates-20261024/python-aggregates-checkpoint.json. The foundation checkpoint remains historical; an
accidental collision in its run 3/4 JSON filenames is documented in the relation
evidence manifest, with new reports separated and original comparison-4 data restored.
Use the external CARGO_HOME/PYO3_PYTHON=Python3.13
for subsequent Python/workspace builds; keep builds/tests serial and sign wheels.

Historical corpus and benchmark figures below describe previously accepted binaries.
The new migration still needs the full unit/corpus/shell/storage/WAL/client verification
and documented speed-memory acceptance. Strict PEG raw ingress, remaining text/value
codecs and fallible-rendering boundaries are open. Python and every selected language
client remain required; preserve the uncached lower-memory controls. The following
migration notes are a chronological checkpoint journal; old diagnostic counts and
pending statuses describe those snapshots and are superseded by the current state above.

New focused evidence includes 5,241 C++ index descriptor cases, 6,988 CTE/macro/lambda
codec cases, 3,494 native exception metadata cases, and 8,050 parser AST/rendering
comparisons plus 26 acceptance/rejection decisions. The 700 invalid-UTF8 parser inputs
remain pending raw ingress and are not counted as passed. Lambda-reference codec/name
checks do not establish SQL rendering parity: C++ deliberately rejects rendering that
transient node, while the current Rust renderer returns its name. Record and close
that difference before final acceptance.

The latest table/pivot stage passes all 218 affected release tests (one pre-existing
exhaustive cast-grid test remains ignored), 15,723 new C++ pivot/value comparisons and
the previous 8,735 cast comparisons. The 15,723 cases cover 3,494 pivot/unpivot AST
wire/render cases and 12,229 value/cast cases; the latter compare successes and exact
exceptions, including 841 plain/cast and 561 SQL exception outcomes. C++ validates
VARCHAR when materializing values: nested values with invalid name bytes can fail
`ToString`, even though a STRUCT SQL literal can keep those bytes.

`Value::to_varchar_bytes` and `try_to_sql_string` expose that native behavior. The
infallible `to_sql_string` wrapper and old text callers still need migration so rendering
exceptions reach the engine/shell; this is not complete native rendering parity. An
unnamed-STRUCT-to-VARIANT probe also fixed a real cast-error distinction: C++ exceptions
from cast binding/execution escape unchanged; only recorded conversion failures get
"Failed to cast value". Scoped common/types/function/AST/parser Clippy with warnings
denied and codegen --check pass. Final workspace compilation and runtime gates remain
open. Exact logs and hashes: `table-name-checkpoint.json` in the external artifact folder.

The statement-name stage now carries INSERT target qualifiers/columns, UPDATE SET
columns, MERGE action/source names, JOIN USING names and COPY column metadata as bytes.
It passes all 86 affected function/AST/parser release tests (one pre-existing exhaustive
cast-grid test remains ignored), 5,241 new C++ comparisons and the prior parser oracle.
The new cases comprise 1,747 INSERT SQL renderings, 1,747 JOIN USING wire/restored-SQL
cases and 1,747 COPY ParseInfo wire/name cases. COPY cases do not verify COPY SQL text or
file execution. Scoped Clippy with warnings denied and codegen --check pass.

The workspace still does not build. Remaining statement and table-name errors reach
real catalog/search-path APIs and filesystem boundaries that must accept native bytes;
do not decode names to text merely to make compilation succeed. No full engine or
client/runtime acceptance is established by these focused tests. Evidence and source
hashes are in `statement-name-checkpoint.json` under the external artifact folder.

The native catalog/storage stage now passes **287 core release tests plus 23 parser
release tests** (one pre-existing exhaustive cast-grid test remains ignored), scoped
all-target Clippy and codegen checks. Catalog names/keys, object/dependency/view names,
type aliases, table storage names and catalog undo/WAL/checkpoint carriers retain bytes.
Snapshot rollback/rename tests cover all 256 byte values, and Unicode names are kept
distinct under C++'s ASCII-only identifier folding.

The four preserved C++ raw-name databases (table, column, schema and enum-type names)
and their four UTF-8 controls now load and scan through the signed Rust catalog/storage
SDK. Copies were appended to, checkpointed by Rust, reopened by Rust and queried by the
C++ CLI: **all eight cross-engine round trips pass**, with two expected rows each. All
original hashes are unchanged. A native C++ metadata probe confirms that the stored enum
column has no alias; an initial harness assumption expecting one was corrected. The
reader is a Rust catalog example, not the public Rust shell: full Rust SQL/shell and WAL
recovery remain unverified. Round-trip report pointer:
`identifier-bytes-20261023/catalog-file-roundtrip-path.txt` under the external artifact
root. No C++ DuckDB engine is linked into the Rust reader.

Context search paths/lookups, CREATE/ALTER and table metadata now retain bytes through
their planner interfaces. Transaction database names and sequence WAL records use byte
carriers and explicit native string serialization. Prepared-parameter maps, export
metadata, COLUMNS aliases and debug plan rendering have also been integrated. Export
filename sanitization now replaces each non-letter byte, matching the frozen C++ source.
That checkpoint had seven planner diagnostics; the renderer continuation below closes
those library compilation errors. Downstream execution/result consumers have not yet
been checked by a successful full build. Rebuild the entire engine and repeat real SQL, shell, corpus
and WAL journeys before claiming acceptance. The logger interface now has a native byte-message method; the runtime logger
implementation and native plan/value formatting callers still require integration.
These remaining gates, language clients and final performance acceptance stay open.

The Context/binder continuation passes **310 core/parser release tests**, with the same
one pre-existing exhaustive cast-grid test ignored. All affected core packages pass
all-target Clippy with warnings denied; codegen --check passes. These tests do not build
or execute the planner. Logs: `context-core-stage-verification.json`,
`context-core-clippy.log` and `context-codegen-check.log` in the external artifact folder.

The renderer continuation now matches **5,832 C++ outcomes**, comparing exact output
or raw exceptions: 4,608 single-byte cases and 1,224 Unicode/layout cases across six
formats, three name/value fields and trees with children. **32 common release tests**
pass, including a 372-case frozen C++ golden subset; scoped all-target Clippy with
warnings denied passes. This verifies the native tree component, not complete public
EXPLAIN/expression/value integration or shell behavior.

RenderTree/RenderParams/output now own bytes and rendering returns Result. Text layout
uses 13,032 bytes of frozen utf8proc Unicode 15.1 properties and Rust grapheme rules;
no C++ is linked. The port matches C++'s invalid-value omission, JSON validation/NUL
handling and uppercase control escapes, empty-line splitting, ASCII-CI first-value map
semantics and target-C-char Mermaid trimming/splitting behavior. Reproducible offline
export/oracle sources are in scripts/; binaries, full outcomes and earlier mismatch
logs remain on the external SSD. Original raw-name databases remain unchanged.

A read-only C++ journey confirms raw-schema SELECT succeeds while SHOW TABLES FROM
that same schema fails with invalid unicode in value construction; the UTF-8 control
succeeds. SHOW now validates its generated VARCHAR filter literal at that actual value
boundary, while catalog/search-path identities retain bytes. Rust public SQL/shell
rechecks remain pending the full build. Renderer evidence: renderer-checkpoint.json under the same external artifact folder;
the following function stage advances the build further. All language clients and final performance acceptance remain
open; keep the uncached lower-memory controls unchanged.

The built-in-function/ENUM continuation passes **197 affected release tests**, with the
same one pre-existing exhaustive cast grid ignored. Types/function/built-ins and
storage/catalog/planner all-target Clippy pass with warnings denied; codegen checks pass.
ENUM dictionaries and codecs now retain bytes through casts, UNION tags and native SQL
rendering. **8,735 C++ ENUM comparisons** match exact wire data, rendered bytes or errors,
including 560 expected exception outcomes. The 50-case golden subset is checked in.

Two new C++ databases (raw ENUM label and UTF-8 control) load through the signed Rust
catalog/storage SDK. Rust appends the second ENUM code on copies, checkpoints them,
and both Rust and C++ reopen with the expected two rows and unchanged label bytes.
Original hashes stay unchanged; the eight older raw-name fixtures also pass read-only
checks. This verifies checkpoint interoperability, not Rust shell or WAL recovery.
Report pointer: enum-file-roundtrip-path.txt in the external artifact folder.

STRUCT/UNION lookups use native ASCII folding; regex group/result names, VARIANT keys,
summary/repeat names and log messages retain bytes. Scalar bind-expression callbacks
can propagate native errors: typeof constructs its VARCHAR while binding; alias keeps
its argument name as bytes and constructs VARCHAR at execution. C++ direct/pruned
journeys confirm that distinction; the new Rust component tests cover the callbacks
and kernel, while full Rust SQL pruning journeys remain pending.

That stage stopped at 25 optimizer diagnostics; the next continuation closes them.
Evidence/hashes: functions-enum-checkpoint.json. Remaining native expression/value,
optimizer/execution/result/logger/parser work, public shell/corpus/file/WAL gates,
selected language clients and final lower-memory performance acceptance remain open.

The optimizer/path continuation passes **187 affected release tests**, all-target
Clippy with warnings denied, and codegen checks. Join-statistics names, late row-id
rewrites, CTE result names, STRUCT/VARIANT paths and ENUM comparisons retain bytes;
STRUCT lookup follows ASCII folding. Rewrites that create VARCHAR constants validate
at C++'s actual Value-construction boundaries. The table-file known-value callback now
accepts byte column names; downstream CSV/JSON/Parquet/runtime adapters still need the
full-build integration.

ColumnIndex and StorageIndex now own raw VARIANT field-name bytes and have native
binary decoders. Generated property structs use ByteString string properties, not a
generic byte-list encoding. **10,482 C++ path comparisons** match exact metadata and
wire round trips across leaf, nested and pushed-down-extract paths; a 42-record golden
subset is checked in. The C++ oracle seeds field objects via its native deserializer
to initialize the otherwise unused/uninitialized index scalar in field constructors.
These are component/codec checks, not public query, storage-scan or WAL acceptance.

That checkpoint stopped at execution; the following stage closes those library errors. Evidence:
optimizer-path-checkpoint.json in the external artifact folder. The full workspace,
public shell/corpus/file/WAL gates, clients and final performance acceptance stay open.

The execution continuation passes **170 affected release tests** (the same pre-existing
exhaustive cast-grid test remains ignored), scoped all-target Clippy with warnings
denied and codegen checks. Execution and its targets type-check. Constraint/ALTER/DDL
names and errors, cast source-column context, CTE/window/pivot/copy metadata, scan
projections and physical plan labels retain bytes. Export SQL is written as bytes and
Value SQL-formatting errors propagate. EXPLAIN and profiling rendering return Result;
full public profiling/SQL timing and error journeys remain unverified.

The operator logger owns byte parameters and constructs checked VARCHAR Values at the
C++ boundary. Normal hash-join logging paths propagate Result; cleanup Drop explicitly
ignores its result. Parquet row-group logging helpers were adjusted to propagate
errors too; Parquet still awaits full-build integration. **3,494 C++ physical projection/
log comparisons** match exact parameter bytes, text or raw exceptions, including 140
expected invalid-Unicode errors; a 16-record independent golden subset is checked in.
These use real physical projection objects, not mock operators or a C++ engine fallback.

The serial release build took 10m52s and was resumed through the same live process,
without restart/overlap. That stage stopped at 25 CSV diagnostics; the following stage
closes those library errors. Evidence: execution-native-checkpoint.json in the external
artifact folder. No new public CLI/C API/client or full corpus/WAL/performance acceptance
is established.

The CSV continuation now compiles all targets and passes scoped Clippy with warnings
denied, codegen checks and **two release integration tests** (104 frozen C++ records).
Column names, supplied column/type maps, COPY names, multi-file union names and schema
errors retain bytes. Cast/sniffer errors and option/prompt buffers retain native names.
Option keys use ASCII matching; header collision folding now follows ASCII semantics.
`ToNamedParameters` propagates checked VARCHAR construction errors, while reject-table
append buffers retain bytes like C++'s direct string_t appends.

**12,228 exact C++ outcomes pass**: 10,482 metadata/error/VARCHAR-boundary comparisons
(six operations × 1,747 names), plus 1,746 real file scans through C++'s table-function
relation and Rust's direct read_csv binder/scanner. All scan values match; 140 expected
invalid-Unicode exceptions from ToNamedParameters match exactly. One empty-name public
C++ scan is preserved separately: its public binder generates C0, whereas the direct
Rust reader SDK exposes the original empty name. It is excluded from the SDK comparison;
public Rust SQL must verify that binder boundary. This is not complete public CSV/shell
acceptance. Native filesystem paths, raw parser ingress and full runtime/reject-table
journeys remain open.

The whole-workspace check at that checkpoint stopped at 213 autocomplete diagnostics.
Evidence: csv-native-checkpoint.json, csv-name-reference-sdk.tsv,
csv-workspace-check-1.jsonl in the external artifact folder. The following core stage
advances type/SHOW names; autocomplete remains unverified.

The unbound-type/SHOW continuation passes **138 scoped release tests**, none ignored,
across types/AST/parser/planner/CSV. All five packages pass all-target Clippy with warnings
denied, and codegen --check passes. UnboundTypeInfo, TypeParameter, TypeExpression and
ShowRef name fields retain bytes; borrowed aliases explicitly serialize as STRING bytes.
SHOW's generated VARCHAR literals validate at the actual C++ value boundary.

**34,940 C++ comparisons pass**: ten modes × 1,747 names × legacy/current serialization.
They compare exact wire bytes, native SQL text and raw binding errors, covering type
names/qualifiers/field aliases, ENUM parameters, direct default binding and SHOW fields.
A 300-record golden subset is checked in. A real legacy-default-binding difference was
fixed: an empty parameter alias uses ParsedExpression::GetName, which falls back to
native expression SQL. Direct C++ verification confirms mixed explicit/empty aliases
produce STRUCT("INTEGER" INTEGER, b VARCHAR); the old test expecting rejection now
asserts that exact structure. The initial failing test log is preserved.

This is metadata/component verification, not full type-rendering parity. The old
LogicalType::to_bytes unbound case and infallible rendering wrappers still need native,
fallible integration. Raw SQL parser ingress and public SHOW/SQL/shell journeys remain
open. Autocomplete candidate/result byte carriers and PEG name integration are WIP:
the fresh all-target check stops at **73 transformer diagnostics**; later workspace
packages remain unchecked by a successful full build. Do not decode native names to
satisfy old text signatures. Evidence: unbound-show-native-checkpoint.json and
autocomplete-native-check-7.jsonl in the external artifact folder.

The low-memory cache policy is unchanged. Python and all other selected clients, final
corpus/shell/file/WAL verification and documented final performance acceptance remain open.

Autocomplete now passes its all-target compile check, and selected autocomplete/types/
AST/parser/planner all-target Clippy with warnings denied passes. Its original 73
transformer errors are resolved through native identities and genuine PEG-token encoding,
without decoding catalog names to text. FunctionExpression/WindowExpression qualifiers
and names, CollateExpression/StringTypeInfo collation and LoadInfo metadata now retain
bytes. Function/window dispatch and collation resolution use ASCII byte semantics;
actual VARCHAR construction in USE/PRAGMA/ORDER BY propagates validation errors.

The autocomplete continuation now passes **154 signed release tests**, zero ignored:
152 affected types/AST/parser/planner/autocomplete tests plus two public completion
bind/scan journeys. PEG journeys cover Unicode INSTALL VERSION/repository, replacement
and table aliases, CTE aliases and named windows. Selected packages and optimizer pass
all-target Clippy with warnings denied; codegen --check passes.

**20,964 C++ outcomes match** exact function/window/postfix/collation/LOAD wire bytes and
native SQL. A 180-record golden subset is checked in. LOAD SQL formatting now matches
the native component, including its omission of version and single-quoted repository.
The initial window probe used constructor INVALID frame boundaries, which C++ refuses
to render. Its corrected name matrix uses the normal unbounded-preceding/current-row
frame in both implementations. Invalid-frame exception propagation remains an open
fallible-AST-rendering gate; the original failed reference/log is preserved.

The public sql_auto_complete bind/scan path with real catalogs matches direct C++
journeys: Unicode démo emits the quoted identifier plus dot, while raw byte FF fails
with the exact invalid-Unicode exception at VARCHAR construction. This verifies that
specific public function path, not the final Rust SQL/shell or every completion ranking.
The earlier **34,940 unbound/SHOW outcomes** still pass after the shared AST changes;
parser regression is **8,076 matched outcomes**, zero mismatches, with **700 invalid-
UTF8 inputs still pending** raw ingress and not counted as passed.

The fresh whole-workspace/all-target check passes autocomplete and optimizer, then
stops at **53 Parquet diagnostics**. Runtime, clients and final public binaries remain
unchecked by a successful full build. Evidence: autocomplete-native-checkpoint.json,
autocomplete-stage-workspace-final.jsonl and their hashed logs/source snapshot on the
external SSD. Final SQL/shell/corpus/C API/storage/WAL, raw parser/filesystem and old
fallible-rendering boundaries, Python and every selected client, and documented final
speed-memory acceptance remain open. The uncached memory baseline is unchanged.

The Parquet continuation now compiles all targets and passes scoped Parquet/function/
execution all-target Clippy with warnings denied and codegen --check. **31 release tests
pass**; two pre-existing Snappy comparison/benchmark tools remain ignored. Schema/path
Thrift strings, reader/writer/COPY/scan identities, FIELD_IDS/shredding keys, VARIANT
dictionaries/objects, enum labels and written-statistics names preserve bytes. Actual
VARCHAR and GeoParquet JSON boundaries retain C++ validation behavior; plan KV metadata
uses STRING bytes rather than lossy UTF-8 conversion.

**6,988 new C++ comparisons pass**: 5,241 exact Thrift schema/path/encryption-path wire
round trips and 1,747 actual GeoParquet JSON/error outcomes, including 140 expected invalid-
UTF8 serialization errors. Geo JSON comparisons are semantic values, not object-key text
ordering. Sixty golden records and a separate all-256-byte VARIANT key test pass. Geo JSON
keys use the C++ c_str NUL view; primary_column retains its explicit length.

Two real C++ files (raw caf-E9 and UTF-8 café top-level/nested names) load through the
signed Rust Parquet SDK with exact names and values. Rust rewrites copies and reopens
them; C++ sees identical original/rewrite outcomes and the original hashes are unchanged.
Both files count two rows. UTF-8 scalar/nested data match exactly. Raw scalar/full nested
materialization throws the same invalid-Unicode value error on both original and Rust-
written files; this is preserved as expected C++ behavior, not counted as successful raw
public SQL materialization. Final Rust public SQL/shell parity at this boundary remains
open. Exact journey evidence: parquet-file-roundtrip-path.txt and its verification-final.json.

COPY RETURN_STATS retains native column identities until checked VARCHAR key construction.
ICU static output labels and a genuine-text mutable reborrow now compile; no new ICU
runtime acceptance is claimed. The fresh workspace check passes these packages and stops
at **13 TPC-H diagnostics**. Evidence: parquet-native-checkpoint.json and
parquet-stage-workspace-check-4.jsonl on the SSD. No final full-engine/corpus/shell/C API/
storage/WAL, selected-language-client or performance acceptance is established by these
component tests. Remaining raw parser/filesystem/fallible-rendering and broader Parquet
features stay open; the uncached memory baseline remains unchanged.

The TPC generator continuation compiles TPC-H and TPC-DS libraries and all selected
targets. Catalog/schema/suffix identifiers remain bytes through generator binding,
schema creation and append lookups. FunctionData::modified_database and planner
statement modification lists now retain database-name bytes; known runtime sequence/
table-function callback signatures were updated, but the full runtime still awaits the
complete workspace build. Static query/result labels encode genuine text at AST edges.

Two signed release integration tests pass (one per generator), each exercising actual
scale-zero bind/scan and table creation with raw catalog/schema/suffix names and UTF-8
controls, including exact modified-database identity. Four direct native C++ schema
creation journeys confirm raw/control behavior for both generators and empty tables.
The C++ probe must register the target in MetaTransaction before invoking the native
wrapper; initial missing-registration failures are preserved as harness evidence.
These checks establish native schema/name handling, not generated row/data parity or
fresh benchmark acceptance. Scoped TPC-H/TPC-DS/function/planner all-target Clippy with
warnings denied and codegen --check pass.

The latest whole-workspace check now stops at **35 JSON diagnostics**, covering JSON
creation/transformation, scan names and native VARIANT integration. Evidence:
generator-native-checkpoint.json and tpch-native-workspace-check-5.jsonl on the SSD.
Selected client bindings, full public SQL/shell/corpus/C API/storage/WAL, raw parser/
filesystem and fallible rendering, and final signed-binary speed-memory acceptance
remain open. No memory-increasing table cache was restored.

The JSON continuation now compiles all targets and passes scoped JSON/function/planner
all-target Clippy with warnings denied and codegen --check. **68 signed release tests
pass**; four pre-existing timing/exhaustive-oracle tests stay ignored. Native scan names,
STRUCT/UNION transform lookups, VARIANT dictionary keys and error metadata retain bytes.
JSON create functions and casts validate STRUCT/UNION name constants at the actual C++
bind-time VARCHAR construction boundary, propagating errors before kernel execution.

**10,482 new C++ comparisons pass**: 5,241 actual relation-query outcomes for STRUCT/
LIST<STRUCT>/cast-to-JSON (including 420 matched invalid-Unicode rejections), and 5,241
native COPY projection renderings for integer/date/timestamp inputs. Ninety golden
records pass. A separate test checks 128 escaped-control/ASCII keys plus two Unicode
keys through JSON-to-VARIANT dictionary conversion; this test is not a cross-engine
file or full VARIANT acceptance claim.

COPY plan rewrites now carry native ParsedExpression trees (function crate depends on
AST), matching the actual C++ copy_json.cpp implementation. Positional references,
strftime format constants, aliases, struct_pack and to_json are constructed directly.
An auxiliary experiment parsing generated text exposed empty/NUL syntax errors in the
old Rust adapter; those are not C++ COPY requirements and are not counted as parity
failures. The final native C++ matrix includes those names and matches. Raw SQL parser
ingress remains separately open.

The fresh full-workspace/all-target check now stops at **14 Arrow diagnostics**. Evidence:
json-native-checkpoint.json, json-name-compare-1.log, json-copy-native-compare-1.log and
json-native-workspace-check-1.jsonl on the SSD. This verifies native JSON component paths,
not complete public JSON file/SQL/shell/corpus behavior. Arrow/client APIs, the remaining
runtime/C API build, full correctness/storage/WAL and documented final performance
acceptance remain open. The uncached lower-memory baseline is unchanged.

The Arrow native-name continuation compiles all targets and passes all-target Clippy
with warnings denied and codegen --check. **11 signed release tests pass**, none ignored.
Imported schema names use the actual Arrow C-string byte view, preserving invalid UTF-8
and truncating at NUL; exported names, nested STRUCT/UNION fields, projected columns and
DuckDB table-schema names retain native bytes. ENUM dictionary export uses full label
byte lengths rather than text carriers. Alias lookup compares raw type-name bytes.

**6,988 exact C++ comparisons pass**: 5,241 schema export/root-import/nested-import
outcomes plus 1,747 ENUM array dictionary outcomes. These compare exported C names/
formats/flags, imported duplicate/empty names, exact nested DuckDB type serialization,
dictionary offsets/data and array indices. C-string NUL truncation differs deliberately
from the dictionary's length-preserving byte data, matching C++. Sixty golden records
are checked in. This is component C ABI schema/data evidence, not complete Arrow/client
acceptance: format and extension-metadata text codecs still need their own boundary audit.

The fresh full-workspace/all-target check now reaches the main rustdb crate and stops
at **205 runtime diagnostics** across result/logging/database/catalog/system-function
consumers. Evidence: arrow-native-checkpoint.json, arrow-native-workspace-check-1.jsonl
and runtime-native-diagnostic-index.json on the SSD. Completing these runtime names is
required before final public binaries, shell/corpus/C API/storage/WAL and selected-client
verification can run. Python and all other clients, raw parser/filesystem/fallible
rendering, and documented final speed-memory acceptance remain open. The lower-memory
uncached baseline is preserved.

Detailed stage logs, exact limitations, source hashes and resume pointers live in
`.context/identifier-bytes-progress.md` and the external artifact folder
`.context/artifacts/identifier-bytes-20261023/`. Do not launch agents or overlap heavy
workloads to finish this integration.

## Where things stand

- **Corpus**: the latest complete serial sweep has **4781 of 4870 pass**, 15 fail, 74 skip;
  C++ is 4795 pass, 1 fail, 74 skip. All remaining Rust failures are the 15 accepted
  divergences in `conformance/divergences.md` (11 C++ extension binaries, 4 expected
  memory errors Rust avoids). No unexplained regressions, crashes or timeouts.
  - The fresh callback/error-byte sweep plus the uncommitted cache flag uses normal thread
    defaults and passes the 4855-file ratchet without rechecks, shrink or verdict changes.
    Every skip reason matches the prior baseline; the 15 failure messages match too,
    apart from a process ID in a temporary filename. `target/slt/rust.jsonl` is refreshed
    from this full run, with its previous contents backed up beside the raw results.
  - An earlier 4870-file sweep ran with one worker and `SLT_THREADS=1`: 4779 pass,
    17 fail, 74 skip. Two tests require normal thread defaults (`test_batch_limit_filters`
    expects a parallel LIMIT, `reset_threads` compares startup threads with RESET); both
    pass on serial rechecks without the override. C++ reproduces the same one-thread
    behavior. That older baseline incorporated two rechecks; its raw results remain in
    the ICU artifact folder. The current canonical results need no reconciliation.
  - The ICU gap is closed (`2fa715c`): all 130 collations match C++ sort-key digests
    across 484,110 strings; all 24 collation files pass. The second gain over the
    previous 4779 baseline is a formerly skipped `require disk_space 40gb` TPC-H
    grouping test, freshly passed by both Rust and C++ as well.
  - `json_serialize_plan` is ported (1486 of 1524 plans byte-identical, work-queue 8).
    Database encryption is ported (`crates/crypto`); Parquet encryption remains open.
  The ratchet `conformance/passing.txt` lists **4855** files (4781 passes + 74 shared
  skips), with zero regressions and no shrink. The C++ reference's previously skipped
  grouping result and `conformance/dashboard.md` are refreshed.
- **Concurrency:** snapshot filtering and lost partial-write undo records are fixed
  (`506354f`). All 100 original stress runs, 20 diagnostic runs and the fresh full sweep
  pass. The earlier `max_swap_space_error.test` verification passed 20 of 20. Rerun a
  file alone and inspect its real failure before attributing it to a change.
- **C API:** 546 of 547 functions; all 30 `test/api/capi` files pass
  (`scripts/capi-tests/run.sh`, `--lib cpp` runs them against the C++ library). ADBC is
  missing. Fresh public binaries on `506354f` also pass 40 C API concurrent-write
  stress runs with the runner's zero-byte checkpoint threshold; 40 preserved-binary
  and ten C++ controls pass. The explicit-transaction lock sequence matches C++.
- **CLI shell (the owner's top priority; engine gaps remain):** `crates/shell` (`rustdb`) is DuckDB's
  shell one to one, linenoise included: all 392 `tools/shell/tests` that pass on the C++
  CLI pass (`scripts/shell-tests.sh --binary rust|cpp`), and 764 of 768 cases of
  `scripts/shell-diff.py` (modes, types, dot commands, options, errors, pty sessions)
  match byte for byte; the four others are known engine differences (work-queue item 3).
  Both suites were reverified after the ICU merge with one worker. Upstream shell tests
  leave temporary paths unquoted; `pytest-ssd` in the ICU artifact folder exposes
  `tmp_path` through the workspace symlink so all test files remain on the SSD.
  `duckdb_functions()` matches DuckDB's exactly.
- **Compression:** `crates/zstd` ports zstd 1.5.6's encoder and decoder (zstd's frames at
  levels -5..3; ruzstd is gone); roaring, hugeint bitpacking and partial blocks match
  DuckDB's layouts (work-queue item 5 lists what is left).
- **Performance** (`docs/perf-backlog.md`, fresh round 6 baseline; speed = C++ time ÷
  Rust time, memory = Rust ÷ C++; 160 result checks pass):

  | suite | speed 14 / 1 threads | memory 14 / 1 threads |
  |---|---|---|
  | TPC-H SF10 | 0.88× / 0.94× | 0.29× / 0.21× |
  | ClickBench | 0.87× / 0.91× | 0.36× / 0.29× |
  | h2o group-by | 1.03× / 0.99× | 0.72× / 0.40× |
  | h2o joins | 1.16× / 1.26× | 0.79× / 0.50× |

  H2O joins meet the revised gates on this run; the other suites have individual slow
  queries. ClickBench database-open q00 uses about 3.2 MB extra peak RSS (1.11× above
  the interpreter). The owner accepts this lower-memory tradeoff as the target baseline; final-binary
  performance acceptance remains open. Persistent table caching is rejected under the
  2026-10-23 policy, and the uncached source behavior is restored.

## Saved work (2026-10-22)

No previous Rust build, corpus run or agent process was active when this session resumed.
The ICU worktree (`worktree-agent-a57faf12816ee7338`) has been merged; keep it and its
artifacts intact. Performance round 6's five saved commits (`1814548` through `155fe70`) are
integrated as `2a4541a` through `1e53786`. They pool vector buffers by size, speed
RLE skips, keep all-row selections implicit, reuse compressed string heaps, and reuse
expression scratch lists and constants. A retained-result lifetime regression test was
added (`547a13b`). All 202 focused release unit tests pass; workspace/all-targets check
and Clippy with warnings denied pass. The focused SQL run has 200 passes and three
shared skips (203 files), with no failures, crashes or timeouts and zero regressions
against the 4855-file ratchet. These focused rechecks retain the prior overall
4781/15/74 results; the subsequent full sweep on `506354f` plus the cache flag confirms
them without rechecks. Shell verification passes with the same five known differences; all eight fresh
performance suites are complete with 160 passing result checks. Final-binary performance acceptance
remains open under the lower-memory policy in `docs/performance-acceptance.md`; that
policy supersedes the original independent speed and memory targets.

The benchmark harness now fails on mismatches or engine errors and retains its
check verdicts in JSON (`65042a1`); six regression tests pass. Older JSON lacks those
verdicts and can conceal failures: saved `r6base-hits-t1.txt` includes a C++ q10 open
failure, so that aggregate is incomplete. New evidence lives under
`.context/artifacts/parity-20261022/`, including the pre-change binaries, unit logs,
focused SQL results and ratchet check. Global rustfmt also finds pre-existing formatting
in untouched files; the integrated code was formatted without unrelated churn. Its brief is `.context/briefs/perf-round-6.md` (base `4dca105`).
Do not launch the historical briefs in parallel: the owner's latest limit is one task.

ICU verification artifacts are under
`.context/artifacts/icu66-resume-20261022/` (the workspace's dedicated external SSD
folder). `differential.py` reruns both engines serially against the saved Unicode inputs.
The six ICU unit tests, workspace/all-targets check and Clippy pass without warnings.
Re-exporting with the saved offline tool reproduces all 2,680,616 data bytes (SHA-256
`9b5516e7609c98b7e25b6ed27ae60ae2ae49ebe1386fa8ef3bccb37b9df3d5ac`).
`scripts/icu-collation-data.sh` and `scripts/conformance.sh` default to `JOBS=1`
for subsequent exporter builds and corpus runs.
The port includes a deliberate termination guard: on rare inputs where ICU's FCD iterator
loops forever, Rust collates the NFD form instead. Such reference hangs are excluded from
byte comparisons; a Rust unit test covers the fallback.

## Historical cache experiment (2026-10-22; rejected 2026-10-23)

Current policy: retain the uncached lower-memory baseline. The uncommitted cache switch
has been removed; its patch/source and uncached binary identities are preserved under
`.context/artifacts/performance-policy-20261023/`. The following investigation is a
historical log. Statements below about an active/uncommitted cache candidate describe
that earlier experiment, not the current source policy.

The working tree retains the uncommitted persistent-table cache experiment in
`crates/storage/src/table/column_segment.rs`. Modern plain/constraint ART disk restoration
and its publication fix are committed and pass the fresh full sweep; the remaining
paths stay open under work-queue 16. Candidate checks and both 160-query benchmark comparisons are saved under
`.context/artifacts/parity-20261022/cache-policy/`. All candidate shell/C API checks
and result comparisons pass, but the cache policy is **not accepted**: q21, q22 and
q28 have memory above C++, despite improved average speed. See the experimental table
in `docs/perf-backlog.md`. Preserve the uncached binaries in `uncached-merged/`.

The initial cache-only full sweep completed at **4780 pass, 16 fail, 74 skip**, zero crashes or
timeouts, with exactly one changed verdict against the prior baseline. The ratchet
correctly fails with one regression, `test/sql/pragma/profiling/test_profiling_fs.test`
(zero `TOTAL_BYTES_READ` on SELECT following reattach). A fresh C++ native-unittest
control passes, the preserved uncached Rust control passes, and the cache candidate
fails again in isolation. Source rebuilds plain indexes while loading the catalog,
warming table blocks at ATTACH. Native persisted-index restoration is work-queue item
16; `.context/index-loading-regression.md` records the investigation. Do not change
profiling counters or tests to hide this gap. The canonical ratchet/results were not
replaced by the failed candidate sweep.

The full-run path is recorded in `cache-policy/full-run-path.txt`; all worker logs and
`comparison.json` are retained. No workload is active after the serial allocation
diagnostic completed. Its report is `cache-policy/alloc-diagnosis/report.json`: cold
single-thread q21 and q28 retain similar table bytes to C++, with approximately 99 MB
and 350 MB extra peak-minus-retained-table memory respectively. This is an allocation
estimate, not a precise heap attribution. q22 used less memory than C++ in this single
CLI run despite its repeated C API benchmark outlier, so cache/filter-history effects
need controlled investigation. Fix the persisted-index regression first, then diagnose
or reject/rework caching's memory outliers before accepting the policy or claiming parity.
The previous signed binaries are the cache candidate; `uncached-merged/` preserves the
other verified variant. The native ART restoration build is complete and signed
(`.context/artifacts/index-reload-20261022/`). All 53 storage unit tests pass, including
modern/deprecated-leaf lazy reload and post-reload mutation. The profiling regression
passes again; 384 affected SQL files pass with nine shared skips (393 total). Ten
cross-engine file cases pass across storage 1.0/1.2/1.5 and GCM/CTR, including mutation,
reopen, cold ART residency and constraints. C++ encrypted fixture writes use its test
switch `force_mbedtls_unsafe`; normal C++ readers work without it. Workspace Clippy
with warnings denied, 30 C API files and 392 shell tests pass. The new full sweep
finished at 4779 pass, 17 fail and 74 skip, zero crashes/timeouts. Exactly two concurrent
checkpoint files regressed; all other verdicts match the canonical baseline. Its unique
path is in `index-reload-20261022/full-run-path.txt`, with `comparison.json` and worker logs.
The first full run of native reload exposed two concurrent checkpoint regressions:
`concurrent_checkpoint_insert.test` and `concurrent_checkpoint_wal_index.test_slow`
read newly serialized index locations before partial blocks were flushed. The
publication fix now requires an explicit writer flush before returning while the
bound-index guard or unbound-storage mutex is held, matching C++ lock/flush ordering.
All 55 storage unit tests pass, including deferred-write and failed-flush retry checks.
Both original concurrency files pass three targeted trials and again in the expanded
451-file cohort (441 passes, ten shared skips, no failures/crashes/timeouts). All ten
cross-engine file cases, workspace Clippy with warnings denied, 30 C API files and
392 shell tests pass on the fix. The old failing full results remain preserved.
The fresh full sweep on `cc5d2c2` plus the uncommitted cache flag finished at **4780
pass, 16 fail, 74 skip**, with zero crashes/timeouts. Both checkpoint regressions pass
in this sweep. The sole unexpected failure is now
`test/sql/update/test_stress_update_issue_19688.test`: the final concurrent
UPDATE/DELETE/INSERT check finds 999 distinct IDs rather than 1000. The ratchet fails
with one regression; canonical results and the 4855-file passing list remain unchanged.
The unique run path is in `index-reload-20261022/full-run-path.txt`; its `comparison.json`
and worker logs preserve the failure. Do not promote this failed run.

Serial repeated checks reproduce the candidate failure twice in 70 runs (68 passes).
The preserved uncached binary passes 69 of 70, with one earlier concurrent-iteration
failure whose abbreviated worker result does not establish the same cause. C++'s native
unittest passes all 20 controls. This is an unresolved concurrency issue, not a proven
cache or index-reload regression. Full logs for the additional 50 checks of each Rust
binary and JSON summaries are in `index-reload-20261022/stress-update/`. No workload is
active after those repeats. Diagnose the missing row before further parity acceptance.

The subsequent investigation reproduced two concurrency defects deterministically.
Column filtering re-read a growing vector's row count after the scan fixed its snapshot
limit; a new match in the final partial vector could be emitted with an old row ID.
Filtering now receives and respects the scan's maximum count. Separately, a conflict in
a later vector, column, validity mask or struct field discarded undo records for earlier
writes. Mutation records now propagate through errors and enter the transaction's undo
log before the error returns. This preserves C++'s behavior: an aborted explicit
transaction keeps earlier writes locked until `ROLLBACK`, then releases them. A live
C++ C API control confirms that lock sequence (`aborted-locks-cpp.log`).

All **80 storage tests pass** (55 unit, 14 MVCC, nine constraints, two type tests), and
workspace/all-targets Clippy with warnings denied passes. The six new regression tests
cover matching/nonmatching snapshot tails, conflicts across vectors and row groups,
multiple columns, NULL validity and struct fields. Each newly exposed defect failed
before its fix; the mutation tests also verify locks remain held before rollback.
The final MVCC rerun after the test-helper lint fix passes all 14 tests.

Release stress checks pass: **100 of 100 original runs and 20 of 20 diagnostic
runs**. The affected SQL cohort has **374 passes and one shared skip** (375 files),
zero failures/crashes/timeouts, and zero regressions against its scoped ratchet. The
first driver invocation incorrectly checked the subset against the entire ratchet and
stopped on missing unrelated files; the corrected scoped check passes without changing
the canonical list or rerunning the already completed stages.

The fresh full sweep is complete: **4781 pass, 15 accepted failures, 74 shared skips**,
zero crashes/timeouts, and **4855 listed, zero ratchet regressions**. The profiling,
both checkpoint and missing-ID stress regressions all pass. Every file's status and
skip reason matches the baseline; accepted failures match after normalizing one
temporary process ID. Raw results, worker logs, `comparison.json` and the prior canonical
result backup are in `full-20261022T211412Z-4173` under the index-reload artifact folder.
The canonical results are refreshed; dashboard counts and the passing list are unchanged.

The serial driver
`index-reload-20261022/stress-update/verify-journal.py` builds and signs the runner,
checks 100 original stress trials plus 20 diagnostic trials, checks the affected SQL
cohort and ratchet, then starts a fresh full sweep only if those gates pass. It stores
the source/binary manifest and all logs under `stress-update/verification/`. Poll the
live handle recorded in `.context/stress-update-investigation.md`; never launch a
duplicate workload. The previous failed full results and canonical ratchet remain
preserved. Shell/C API binaries still require rebuilding and
verification on the final source; an earlier partial release build was deliberately
stopped after the runner linked, before finishing the remaining packages.
The completed sweep ran through `resume-after-cohort.py`, which verified the
unchanged runner hash and source, checks the scoped ratchet, then resumes at the full
stage. Its unique directory is recorded in `index-reload-20261022/full-run-path.txt`.
`verify-post-full.py` completed successfully after that review. Fresh signed public
binaries pass all 30 C API files, 392 shell tests/three shared skips and the 727-case
shell comparison (zero unexpected differences, the same five known gaps). Forty C API
stress runs with the SLT checkpoint settings pass, as do 40 preserved-binary and ten
C++ controls. The live three-connection explicit-transaction lock sequence matches
C++ exactly. Its unique output directory is in `stress-update/post-full-path.txt`,
with `verdict.json` and signed identities. Both harnesses re-sign their public binary
before testing, so the manifest retains initial and final signed-file hashes. The SLT
hash remains the hash used for the full sweep. Both verification drivers are terminal;
no build or test workload remains active at this checkpoint.

The lazy type-catalog gap is now ported and verified. Builtin entries are real internal,
temporary, committed catalog objects: first lookup preserves spelling, scans create
the remaining lowercase defaults, and failed binds/rollbacks retain the same state as
C++. Suggestions compare the catalog map's original keys, including invisible versions.
Type binding follows C++'s fallback and qualification rules, keeps builtin modifiers,
and distinguishes type scopes from view scopes by default-schema precedence. This
fixes builtin shadowing and the cross-catalog ALTER enum fallback without weakening
the test. `duckdb_types()` reads actual entries and uses logical type IDs for internals.

Validation: six catalog unit tests, workspace/all-targets Clippy with warnings denied,
36 new unmarked byte-for-byte shell cases, the full 763-case shell comparison (zero
unexpected differences, five existing known gaps), and 882 affected SQL files (875
passes/seven shared skips, zero regressions). Two enum/schema/index files created by
opposite engines pass mutation/checkpoint/read-only reopen in both directions, with
unchanged hashes for read-only checks. The fresh full sweep has 4781 passes, 15 accepted
failures and 74 shared skips: every status, skip reason and normalized failure message
matches the baseline; the 4855-file ratchet is unchanged and passes.

Fresh public binaries pass all 30 C API files and 392 shell tests/three shared skips.
An 18-query, three-connection C API sequence matches C++ exactly, including enum vector
retrieval, connection-local defaults, rollback, shared types and schema precedence.
The comparison helper initially dereferenced a null legacy enum fetch; it now uses the
chunk/vector API on both engines. That helper fault did not require engine changes.
Artifacts: `.context/artifacts/shell-type-catalog-20261023/` (the final full,
verification and public directories have pointer files and manifests). The canonical
results are refreshed with a preserved prior copy; all drivers are terminal and no
build/test workload remains active. Remaining shell gaps and the cache performance
experiment stay open. `.context/shell-type-catalog-investigation.md` has the detailed
source findings and verification history.

Native disk restore covers plain and stored constraint indexes so far; expression/WAL,
pre-v0.10 and fallback paths remain open under work-queue 16. The cache policy is still
uncommitted and unaccepted because its memory/performance gates remain unresolved.
Details: `.context/index-reload-progress.md`.

The raw-byte shell work remains open. Its first shared boundary is implemented:
`Value::try_varchar(&[u8])` validates bytes with DuckDB's value-construction error
classification; the C API constructor and appender's fallback use it. Unchecked string
storage and the appender's direct paths retain their existing validation timing. All
102 type/vector unit tests and workspace/all-targets Clippy pass. Fresh signed public
binaries agree with C++ on 65,823 byte sequences (18,445 accepted, 47,378 rejected),
including exact accepted-byte round trips and embedded NULs; all 30 C API files and
392 shell tests/three shared skips pass. This behavior-preserving constructor relocation
does not close the raw input, parser, identifier or error-byte gaps. Artifacts and
manifests: `.context/artifacts/shell-bytes-20261023/`; source/probe notes:
`.context/shell-bytes-investigation.md`. No job is active after these checks.

The initial scalar error-byte boundary (`983e3eb`) preserves error-message bytes: `Error` owns bytes and
provides native byte formatters; scalar C API bind/init/execute callbacks and SQL
`error()` keep invalid UTF-8 intact. Native C API error accessors use those bytes.
NUL sanitization runs before JSON conversion, and JSON control escapes use DuckDB's
uppercase hex digits. `scripts/capi-error-bytes.py` compares 2,128 cases with C++:
all byte values and selected sequences, callback phases and raw-vector SQL errors,
direct/prepared statements, plain/JSON errors and connection recovery. All match.
The 23 common unit tests, workspace/all-targets Clippy, 30 C API files, all 765 shell
differential cases (zero unexpected differences, five known) and 392 upstream shell
tests/three shared skips pass on fresh signed binaries. Two new unmarked shell cases
cover NUL/control/Unicode messages and recovery. The full 4,870-file sweep has 4,781
passes, 15 accepted divergences, 74 shared skips and no crashes/timeouts; every status,
skip reason and normalized failure message matches the prior baseline. The 4,855-file
ratchet has zero regressions or new entries. Canonical results are refreshed with the
prior copy preserved. Public/full manifests and pointer files are under
`.context/artifacts/shell-bytes-20261023/` (`raw-errors-path.txt` and
`raw-errors-full-path.txt`). Both validation drivers are terminal. This does not close
raw shell input, parser/name bytes or legacy text error wrappers. The cache experiment
remains uncommitted and unaccepted.

The remaining native callback error carriers are now byte-based too: table,
aggregate (including deferred errors), COPY, replacement scans and casts. The shared
cast/JSON transform/scanner path preserves byte messages, source-column context and
DuckDB's first-nonempty TRY_CAST error. Aggregate state-size errors now occur during
physical preparation after optimization; SQL PREPARE handles its contained plan too.
Pruned aggregates do not invoke the callback. Window aggregate state-size errors stay
at execution, matching C++. JSON-mode prepare no longer appends a caret to raw messages
beginning with `{`.

The expanded `scripts/capi-error-bytes.py --family all` oracle has 13,832 unique cases:
2,128 scalar, 2,128 table, 5,320 aggregate, 2,128 COPY, 532 replacement and 1,596 cast.
It covers all byte values/selected sequences, plain/JSON, direct/prepared statements,
empty-input/deferred errors, combine, pruning, SQL PREPARE, window timing, CAST source
context, TRY_CAST NULL results and recovery. All match C++ byte for byte. All 35 signed
function-library unit tests and workspace/all-targets Clippy pass, as do all 30 C API
files, 765 shell cases (zero unexpected differences/five known), 392 upstream shell
tests/three skips and the full 4,870-file corpus (4,781 pass, 15 accepted divergences,
74 shared skips, zero crashes/timeouts). Every status, skip reason and normalized
failure message matches the previous baseline; the 4,855-file ratchet is unchanged.
Canonical results are refreshed with the prior copy preserved. Both drivers are
terminal; manifests/pointers are in `.context/artifacts/callback-bytes-20261023/`
(`first-path.txt`, `final-path.txt`). Raw shell/parser/name bytes and legacy text
wrappers remain open, as do the other work-queue and performance gates. The original
cache experiment is excluded from this callback change and remains unaccepted.

Shell ingress now keeps byte-owned lines, SQL accumulation, echo and linenoise
history/completeness checks. Dot-command tokenization decodes escapes as bytes and
terminates each decoded argument at NUL, like C++ C strings. A byte callback interface
carries literal `.print` output without decoding; raw command-name lookup/errors also
retain bytes. Engine errors use the native byte formatter. Valid UTF-8 still uses the
existing highlighter; invalid-byte highlighting remains plain raw output until that
text-only boundary is ported. Other dot callbacks explicitly adapt to their existing
text state; SQL execution and argv still have legacy UTF-8 handoffs. This does not
establish raw SQL/parser/name/argv parity and adds no blanket UTF-8 SQL rejection.

The ingress step passes 14 shell and 23 common signed release unit tests plus
workspace/all-targets Clippy. All 778 cases in `scripts/shell-input-bytes.py` match C++
(all single-byte raw/escaped arguments and command names plus selected sequences).
All 768 shell differential cases have zero unexpected differences and four known;
392 upstream shell tests pass with three shared skips. `input-latin1-dot-print` is
now unmarked and passes; three additional unmarked cases cover octal/NUL handling,
quoted raw input and raw command-name errors. The full SQL corpus was not repeated
for this frontend step; the last accepted full sweep remains the callback-byte run.
Artifacts: `.context/artifacts/shell-input-bytes-20261023/verify-path.txt`.

Fresh C++ file probes expose the persisted-name boundary: raw table, column, schema
and enum-type names can be written/checkpointed/reopened by C++, while Rust rejects
all four with `Serialization Error: Failed to deserialize: string is not valid UTF-8`.
The corresponding valid-UTF-8 name controls pass on both engines, and every read-only
file hash stays unchanged. Fixtures/report: `shell-input-bytes-20261023/raw-name-files/`
under the external artifact root. The binary deserializer already has raw string-byte
access; typed name storage and its UTF-8 adapter need the remaining port. These
fixtures must be handled through actual byte-owning identifiers, without encoded
placeholder names or globally rejecting invalid SQL.

The typed byte-string codec foundation is verified separately. `ByteString` owns raw
bytes with checked UTF-8 access and no implicit text display. Binary properties and
in-memory JSON documents preserve those bytes; normal JSON text output retains C++'s
UTF-8 rejection. All 271 C++ property/default-property/JSON comparisons match, including
every single byte, embedded NULs and long strings. All 25 common and six serde unit
tests pass, as do workspace/all-targets check and Clippy with warnings denied. Evidence
and source hashes: `.context/artifacts/identifier-bytes-20261023/foundation-status.json`.
Actual parser/AST/catalog names are not migrated by this foundation; the four raw-name
file gaps remain open. Continue with persisted column names and their query-result path.

## How to work

- Build and sign: `cargo build --release -p slt -j 1 && scripts/sign.sh target/release/slt`.
- One file: `target/release/slt exec --engine rust --root .context/duckdb-download/duckdb-1.5.6 test/...`.
- Subset: `JOBS=1 scripts/conformance.sh test/sql/<dir> ...`; full:
  `JOBS=1 scripts/conformance.sh > "/Volumes/amirs ssd/ai context/conductor/duckdb-rust/logs/main/<name>.log" 2>&1`.
- The C++ reference CLI is `.context/duckdb-download/duckdb-1.5.6/build/release/duckdb`
  (run it from /tmp); its library is `.../build/release/src/libduckdb.dylib`. Use it to
  settle exact behavior and error texts and for cross-engine file round trips.
- Merging an agent branch: conflicts in `conformance/dashboard.md` take main's side (it is
  regenerated); check `conformance/passing.txt` stays sorted without duplicates; run
  `cargo check --workspace --all-targets -j 1`, the affected corpus directories, then a full run.
- Unit tests: build with `cargo test --workspace --release -j 1 --no-run`, sign the
  generated test executables, then run them serially with `--test-threads=1`. The older
  workspace baseline was 668+ passes; this continuation executed 80 storage tests and
  the changed ICU crate (6/6), not the entire workspace unit suite.

## Next steps, in order

1. Continue the remaining shell engine differences, the owner's top priority
   (work-queue 3). Lazy type catalog/suggestion parity, its full corpus and fresh public
   checks are complete. Finish the other native
   persisted-index paths (16); the profiling and concurrency regressions are fixed.
   Keep the rejected caching policy removed and preserve the lower-memory baseline;
   evaluate speed and memory together and document per-query outliers. Complete the
   Python/other client gates in `docs/language-bindings.md`. Work
   down the rest of `docs/work-queue.md` sequentially. ICU verification is complete; Parquet encryption (15) remains.
2. Keep one workload at a time. Use `JOBS=1` for canonical conformance runs; do not
   force `SLT_THREADS=1` globally because tests of thread defaults and parallel plans
   intentionally depend on the normal setting. It remains useful for focused diagnostics.
3. TPC-DS is ported (`crates/tpcds`, all 25 files pass). Its `dsdgen`, like TPC-H's
   `dbgen` in `crates/tpch`, carries TPC's license, not MIT — the owner should review the
   TPC terms before rustdb is published; both stay optional extension crates so the core
   is MIT.
4. Complete final performance acceptance against the approved lower-memory baseline,
   with result checks and per-query outlier reporting; exact C++ speed/memory parity is
   not required. Complete differential fuzzing and all selected language-client gates
   before M9 sign-off in `docs/porting-plan.md`.


The runtime continuation (2026-10-24) has reduced the scoped `rustdb --lib` check from
181 to **15 diagnostics**, in appender SQL construction and COPY DATABASE. This is a
compilation checkpoint, not a successful runtime/workspace build. Runtime result names,
search-path/default-database state, database modification lists, attached lookup/rename,
file-reader metadata and sequence names now retain bytes. Invalidation/checkpoint/WAL
failure messages and filesystem logging also retain bytes. Secret names and persistent
secret filenames retain bytes; the existing nontransactional/custom secret-file-format
gaps remain open. LOAD/INSTALL uses byte names, native Unix paths, binary STRING install
metadata and byte HTTP request paths; complete filesystem/configuration parity is not
established.

System-table VARCHAR construction is now fallible instead of decoding names for old
text interfaces. Its **bind-versus-scan error timing remains open**: the current runtime
collects rows eagerly during binding, whereas the C++ system scans construct their
Values during scanning. Profiling now constructs checked VARCHAR Values for extra-info
MAP keys/values at the C++ `CreateTree`/`MergeOperatorExtraInfo` boundary, and propagates
native renderer failures and byte output. These runtime paths still need public-journey
and oracle verification; compilation does not establish their behavior.

Scoped foundation verification passes **138 signed release library tests** (catalog,
function SDK, built-ins and storage), none ignored. All-target Clippy with warnings
denied passes those four packages plus planner; codegen --check passes. A further
signed file-logging test matches **8,735 frozen C++ cases**: four file-handle operations
for each of 1,747 byte paths, plus 1,747 checked profiler-MAP constructions (140 expected
invalid-Unicode exceptions). Its 115-record frozen fixture passes. This checks logging
and the Value boundary, not QueryProfiler or complete runtime execution.

Evidence: `runtime-native-check-18.jsonl`/`.log`, `runtime-foundation-lib-2-summary.json`,
`runtime-foundation-all-target-clippy-2.jsonl`, `file-logging-reference-2.tsv` and
`runtime-codegen-check.log` in the external `identifier-bytes-20261023` directory.
The first file-logging comparison exposed a harness mismatch between C++ prefixed and
Rust raw exception messages; the corrected oracle compares raw messages on both sides.
The original failed log remains preserved. The first broad test build was interrupted
after source changes so that final tests could be rebuilt against current code; it is
not counted as successful verification. Raw SQL parser ingress is required for
generated appender/COPY SQL; do not insert a lossy or checked byte-name-to-String adapter
to quiet these errors. Final shell, corpus, storage/WAL, C API, Python/selected clients
and documented speed-memory acceptance remain open. The uncached block-release policy
is unchanged.


The native Postgres-parser continuation (2026-10-24) now compiles all targets and
passes all-target Clippy with warnings denied. **39 signed release tests pass**, none
ignored. The scanner accepts native bytes, terminates input at NUL as C++ does, preserves
raw identifier/string/dollar-literal payloads and keyword casing, and leaves literal
validation to the later DuckDB Value-construction boundary. Parser exceptions retain
raw bytes and truncate at the exact 1,023-byte `vsnprintf` boundary, including a partial
UTF-8 sequence. Native Unicode-space stripping and tokenization APIs preserve other
bytes. The development tree-dump/comparison tools now use byte streams instead of lossy
text, and a differential mismatch makes the checker fail.

**19,708 exact C++ comparisons pass**: 9,854 SQL inputs in each of case-preserving and
ASCII-folding modes. Each mode has 9,487 identical accepted Postgres trees and 367
identical rejected errors/positions; the input set includes 1,238 invalid-UTF-8 queries,
NUL termination, every single input byte, malformed/long inputs and Unicode spaces.
The reference compiles the ten unchanged libpg_query sources of the frozen DuckDB 1.5.6
snapshot; it does not link a C++ engine into shipped Rust artifacts. The 130-record
frozen fixture passes. The native node generator matches the checked-in node types.
This proves the scanner/grammar/Postgres-tree component, **not full DuckDB AST, engine,
shell or client acceptance**.

The next gate is the DuckDB AST transformer's remaining text signatures (95 scoped
compile diagnostics). It must receive byte names, construct checked VARCHAR literals at
the actual C++ boundary, and preserve raw query/CREATE SQL/parameter identities before
appender/COPY SQL can use the native ingress. The earlier 700 pending full-AST byte
queries are still pending, not counted as passed by these Postgres-tree comparisons.
Evidence: `pg-native-checkpoint.json`, `pg-native-tests-3-summary.json`,
`pg-native-comparison-2.log`, `pg-native-fold-comparison-2.log`, `pg-native-clippy-3.jsonl`,
`pg-native-node-generator-check.log` and `pg-native-parser-integration-1.jsonl` in the
external `identifier-bytes-20261023` directory. The lower-memory block-release policy is
unchanged. Complete runtime/shell/corpus/storage/WAL/client/performance acceptance
remains open.


The full DuckDB AST/native SQL ingress continuation (2026-10-24) now compiles all
parser targets and passes scoped common/serde/AST/parser all-target Clippy with warnings
denied and codegen --check. **73 signed release tests pass**, none ignored; 205 new frozen
C++ records cover raw SELECT/error cases and raw statement codecs. The parser exposes
`parse_bytes`, `parse_bytes_with_options` and native statement splitting. Query source,
CREATE SQL, parameter identities/maps, identifiers, option maps/sets and additional
statement metadata retain bytes. Their serialized representation is still STRING;
case-insensitive sets now serialize native key types without writing byte lists.
The former checked name-to-text adapters in column constraints and generated PIVOT SQL
are removed. VARCHAR literals and generated constant expressions validate at the actual
C++ Value-construction boundary. Invalid raw ENUM labels retain bytes as C++'s
`StringVector::AddStringOrBlob` does, instead of taking the checked literal path.

**24,499 exact C++ full-AST comparisons pass**, with no byte inputs skipped:

- 8,776 SELECT binary-AST/original-SQL and processed error/metadata outcomes. All 700
  formerly pending byte-ingress inputs are included and pass.
- 15,723 statement outcomes across CREATE TABLE/NOT NULL, macro defaults, ALTER SET/
  RESET options, named parameters, COPY option keys, enum/index metadata and COPY file
  literals. There are 15,428 accepted statements (including 3,339 COPY cases) and 295
  matched errors. The test compares stored SQL bytes and binary metadata, separately
  captures COPY's nonserialized parsed-option keys, and verifies codec read/write round
  trips, including native case-insensitive sets.

The original saved SELECT reference used newly thrown C++ exception JSON, while Rust's
error is a caught ErrorData. Its 56 field-order differences have identical decoded
class/message/metadata. A fresh C++ oracle now compares ErrorData on both sides without
changing engine error formatting. That probe initially rendered four SELECTs after a
legacy serialization round trip; it now renders the original parsed tree on both sides.
All successful bytes/renderings remain identical to the original saved reference. Both
failed comparisons and the corrected evidence are preserved. An initial COPY fixture
used unsupported `option=value` syntax; the corrected matrix uses `option value` and
includes successful native COPY metadata, rather than counting those syntax errors as
COPY-key acceptance.

Evidence: `parser-native-checkpoint.json`, `parser-native-tests-2-summary.json`,
`parser-native-select-final.log`, `parser-native-statements-final.log`,
`parser-native-clippy-4.jsonl`, `parser-native-codegen-check.log` and
`parser-native-workspace-check-3.jsonl` in the external `identifier-bytes-20261023`
directory. The workspace now stops at 57 planner diagnostics; runtime/shell/C API,
public file/WAL journeys, final corpus, Python/selected clients and documented final
performance acceptance remain open. Native error highlighting and the previously
recorded fallible rendering boundaries also remain open. The uncached block-release
policy is unchanged.

Catalog/storage all-target Clippy also passes after checkpoint SQL initialization and
native unbound-index-type integration (`parser-native-catalog-clippy-1.jsonl`). This is
compilation/lint evidence; it does not replace a new cross-engine file/WAL journey.


The planner/native path continuation (2026-10-24) compiles planner/function SDK all
targets, passes all-target Clippy with warnings denied and codegen --check. COPY/export
logical metadata and SDK bind inputs now carry byte paths, format and option names;
SET/RESET/PREPARE/PRAGMA and bound-parameter identifiers remain bytes through the planner
and generated STRING properties. Secret storage/option identities also retain bytes.
This verifies interfaces and the scoped behaviors below, **not full COPY/export or
runtime execution**: downstream CSV/JSON/Parquet/execution/client integration is pending.

**59 signed release tests pass**; one existing exhaustive cast-grid test is ignored.
**28,021 new exact C++ comparisons pass**: 26,247 path expansion/generic/local
canonicalization outcomes, 27 extra path edge cases, and 1,747 bound-parameter binary
metadata/native text outcomes. The parameter test uses the actual BoundParameterMap
and additionally checks shared bind data for ASCII-case variants. There are 61 stable
path fixtures and 53 parameter fixtures in source. Access checks now preserve byte paths
and error messages instead of decoding them. The real SSD journey verifies Unicode
file read/write, raw-byte allow/deny/home expansion, and rejection of sibling-prefix,
parent-directory and symlink escapes from an allowed directory.

The first path matrix exposed four mismatches; matching C++ requires its all-empty
string-delimiter split fallback (e.g. generic "/" becomes "//"), unknown `file://` URL
absolute-path behavior and the C-string `realpath` boundary. The corrected matrix passes.
The original real-path test attempted invalid-UTF-8 directory names, which this APFS
volume rejects with errno 92. A signed C++ LocalFileSystem probe reports the same
Illegal byte sequence. The final test uses real Unicode names for OS I/O and preserves
raw bytes in permission checks/errors; it does not claim APFS can create invalid-UTF-8
filenames. The original failed test and C++ rejection evidence remain preserved.

Evidence: `planner-native-checkpoint.json`, `planner-native-tests-2-summary.json`,
`planner-native-path-tests-2-summary.json`, `filesystem-native-comparison-2.log`,
`filesystem-native-extra-comparison-2.log`, `planner-parameter-native-comparison-1.log`,
`planner-native-clippy-4.jsonl`, `planner-native-codegen-check.log` and
`planner-native-workspace-check-1.jsonl` in the external `identifier-bytes-20261023`
directory. The fresh workspace check stops at five CSV diagnostics. Other legacy
text-only filesystem APIs, non-Unix path semantics, full engine/shell/C API/storage/WAL,
final corpus, Python/selected clients and documented performance acceptance remain
open. The uncached lower-memory policy is unchanged.


The CSV native-path/file-list continuation (2026-10-24) compiles all CSV targets and
passes all-target common/function SDK/CSV Clippy with warnings denied plus codegen
--check. **Four signed CSV release tests pass**, none ignored (the crate has only four
release tests; this is not a corpus count). File lists, local glob expansion, CSV buffers,
scan/schema/sniffer/error/reject paths, file-filter callbacks and COPY initialization
now carry bytes. Native path checks are retained; directory entry names are read as OS
bytes rather than lossy text. Option-name dispatch compares bytes. Additional option
value/display codecs that still use text are not accepted by this checkpoint.

**13,577 exact C++ comparisons pass**: 10,075 hive parse/URL-decode/VARCHAR/BIGINT
outcomes (2,527 expected errors) and 3,502 glob lists/errors against a real SSD fixture
with Unicode filenames, nested directories and symlinks. Hive partition keys/values
retain bytes through parsing. URL decoding now preserves bytes until its actual C++
UTF-8 validation boundary and returns the same native error; typed hive values then use
the checked VARCHAR constructor. Auto-detection also propagates constructor failures
instead of silently replacing bytes. Seventy-five frozen C++ hive records pass in-source.

A real signed Rust journey expands a Unicode path, scans the CSV as INTEGER values
[42, 7], and writes BLOB bytes 610062ff through the native COPY path callback. A signed
C++ CLI journey produces the same values and file bytes on the SSD. This is direct CSV
SDK/file and COPY-function callback evidence, **not full runtime SQL COPY acceptance**.
The first glob comparison matched 3,501/3,502 patterns; the correction reproduces C++'s
NUL-terminated OS existence check while preserving the returned path's full bytes.
The failed log remains preserved. Other native OS read/write/NUL boundaries and the
pre-existing delimiter/value display conversions still require their own audit.

Evidence: `csv-native-path-checkpoint.json`, `csv-native-path-tests-1-summary.json`,
`csv-hive-native-final.log`, `csv-glob-native-final.log`, `csv-native-cpp-journey.json`,
`csv-native-path-clippy-4.jsonl`, `csv-native-path-codegen-check.log` and
`csv-native-path-workspace-check-1.jsonl` in the external `identifier-bytes-20261023`
directory. The fresh workspace check stops at 14 execution diagnostics; downstream
JSON/Parquet/runtime/client consumers remain unchecked by a complete build. Final
shell/corpus/C API/storage/WAL, Python/all selected clients and documented performance
acceptance remain open. The uncached block-release policy is unchanged.


The execution native COPY/export-path continuation (2026-10-24) compiles execution
all targets and passes all-target execution/planner/AST Clippy with warnings denied and
codegen --check. **36 signed release tests pass**, none ignored, covering window,
storage-backed operators, pipelines, native physical metadata, bound parameters,
filename fixtures and the new physical COPY/export journeys. Physical COPY state,
partition directories, returned filenames, cleanup and temporary-file rename retain
bytes. Filename-pattern literals and generated paths are native; numeric/UUID text
remains text. Generated pattern properties still write STRING bytes.

**12,229 exact C++ comparisons pass**: 10,482 filename-pattern metadata/deterministic
path cases and 1,747 export path SQL literals. UUID pattern metadata and UUID presence
are compared; random UUID values are not asserted byte-identical. There are 174 frozen
filename records plus 38 export-literal records in source. The first pattern comparison
exposed eight empty/slash-only parent path differences; C++ JoinPath always adds a
separator for a nonempty parent, even if it already ends in one. The correction matches
all cases. The initial failed log is preserved.

A signed Rust physical COPY pipeline writes a Unicode SSD path, renames its temporary
file, returns the final path/row count and produces BLOB bytes 610062ff. A signed C++
CLI journey confirms row count 1, the final returned filename, identical BLOB bytes and
no temporary file. A separate physical export source test writes exact schema.sql and
load.sql bytes with raw table/path metadata. C++'s export uses SQLString directly, so
raw export file literals are quoted without an artificial VARCHAR constructor check;
not-null column constants and returned COPY file Values retain their actual checked
construction boundary. This is physical-operator/component evidence, **not complete
runtime SQL COPY/EXPORT or storage/WAL acceptance**.

Evidence: `execution-native-path-checkpoint.json`, `execution-native-path-tests-2-summary.json`,
`filename-native-comparison-2.log`, `export-path-literal-comparison-1.log`,
`execution-native-copy-cpp.json`, `execution-native-path-clippy-4.jsonl`,
`execution-native-codegen-check.log` and `execution-native-path-workspace-check-1.jsonl`
in the external `identifier-bytes-20261023` directory. The latest workspace check
reaches Parquet and stops at 20 diagnostics. Parquet/JSON/runtime/client propagation,
full shell/corpus/C API/storage/WAL verification, all selected language bindings and
final documented performance acceptance remain open. Other OS/NUL/extension/value and
fallible rendering boundaries remain subject to their recorded audits. The uncached
lower-memory policy is unchanged.


The Parquet native-path continuation (2026-10-24) carries paths through reader/writer,
scan file lists, COPY callbacks, metadata-cache keys and shared external-cache entries
as bytes. Operator-log info retains bytes until its actual checked VARCHAR construction.
Parallel scan source parameters now retain bytes through execution profiling. Cache
sizing, enablement, eviction and table-block retention policies are unchanged.

**93 signed function SDK/Parquet release tests pass**, zero failures; three existing
tests remain ignored (Snappy tool/benchmark and full cast grid). The four new tests
cover all 256 cache-key bytes, a Unicode-path Parquet write/read/reopen with metadata
reuse, frozen native open error JSON/errno, and a real embedded-NUL OS read while
retaining the complete native key. **1,756 exact C++ open comparisons pass**: 1,747
byte-path cases plus nine real filesystem edges. The initial matrix failed all 1,747
cases because errno was omitted and NUL open behavior differed; its failed log remains.
The corrected native open copies thread-safe OS error bytes, includes errno and uses
C++'s C-string OS boundary while keeping full paths in diagnostics and cache keys.
Directory opens succeed like C++ (later read behavior is a separate boundary).

The signed cross-engine SSD journey creates a Unicode file/column in C++, reads it in
Rust, rewrites/reopens it in Rust, and reads the rewrite in C++. Both directions return
[42, 7] with column 値; the original SHA-256 is unchanged. This is Parquet SDK/file
component evidence, not final runtime SQL COPY/read_parquet or storage/WAL acceptance.
All-target execution/function SDK/Parquet Clippy with warnings denied and codegen
--check pass. A fresh workspace check passes these crates and stops at 23 JSON errors.

Evidence is in `parquet-native-path-checkpoint.json`, `parquet-native-path-tests-2-summary.json`,
`parquet-native-open-final.log`, `parquet-native-open-edge-final.log`,
`parquet-native-path-cross-engine.json`, `parquet-native-path-clippy-3.jsonl`,
`parquet-native-path-codegen-check-2.log` and `parquet-native-path-workspace-check-2.jsonl`
in the external `identifier-bytes-20261023` directory. Other writer/create/NUL and
cache-lookup OS boundaries, non-Unix paths, and pre-existing lossy metadata/statistics
rendering remain open (`parquet-native-path-followup.md`). JSON/runtime/client integration,
full shell/corpus/C API/storage/WAL, Python and every selected client, and documented
final performance acceptance remain open. The lower-memory baseline is preserved.


The JSON native-path continuation (2026-10-24) carries reader paths, pipe-content map
keys, COPY FROM inputs/options, scan metadata and hive keys as bytes. Reader and COPY
option names compare ASCII bytes directly; unknown keys and NULL diagnostics preserve
native bytes rather than using an ASCII/UTF-8 adapter. Filename values use the actual
checked VARCHAR construction boundary. OS file/metadata calls convert native path
bytes at their filesystem boundary; no lossy path decoder was added.

**15 signed JSON release tests pass**, zero failures, with three existing timing probes
ignored. The public read_ndjson bind/scan journey reads a Unicode SSD path and column,
returns exact filename/hive metadata and values [42, 7], then exercises the JSON COPY
FROM bind/scan callbacks with INTEGER target data. A signed C++ CLI journey confirms
matching filename/hive rows and COPY FROM values on the SSD. This is JSON SDK/component
verification, not complete runtime SQL or shell acceptance.

**12,262 exact C++ comparisons pass**: 7,021 new actual JSONMultiFileInfo reader/COPY
option state/error outcomes and 5,241 rerun native COPY projection cases. Option cases
cover raw unknown keys, NULL errors, ASCII case variants and COPY argument cardinality;
82 frozen option records are in source. All-target JSON Clippy with warnings denied
and codegen --check pass. A fresh workspace check passes JSON and reaches 48
autocomplete parser-transformer/AST diagnostics.

Evidence: `json-native-path-checkpoint.json`, `json-native-path-tests-2-summary.json`,
`json-native-option-comparison-1.log`, `json-native-copy-plan-comparison-1.log`,
`json-native-cpp-journey.json`, `json-native-path-clippy-2.jsonl`,
`json-native-path-codegen-check.log` and `json-native-path-workspace-check-1.jsonl`
in the external `identifier-bytes-20261023` directory. Embedded-NUL/errno OS handling,
FIFO and parallel-range journeys, non-Unix paths, and option-value text boundaries
remain open (`json-native-path-followup.md`). Autocomplete/runtime/client integration,
full shell/corpus/C API/storage/WAL, Python/all selected clients and final documented
performance acceptance remain open. No table caching or memory policy changed.


The PEG/autocomplete integration continuation (2026-10-24) carries new AST option maps,
COPY/EXPORT format/path fields, parameter metadata, attach/secret/index/setting names
and statement source through native carriers. Existing Unicode token strings encode
into byte names at the current PEG text ingress; this does not establish raw-byte PEG
tokenization. Statement source slicing no longer uses a lossy UTF-8 decoder. PIVOT
statement helper output stays native rather than decoding generated SQL into text.
COPY path/format Values and partition column references use native value bytes.

**18 signed autocomplete release tests pass**, zero failures and none ignored. **188
direct C++ PEG comparisons pass**: 182 actual PEGTransformerFactory AST binary/source
records and six exact caught-error JSON outcomes. Cases cover Unicode/control names,
COPY paths/format inference/options, table/index option maps, SELECT parameters and
CTEs; errors cover duplicate/invalid options and mixed named/positional parameters.
All 188 records are frozen as regression fixtures. All-target autocomplete Clippy with
warnings denied and codegen --check pass.

The fresh integration check also exposed one empty SQL-source carrier in each of
TPC-H/TPC-DS, now encoded as an empty ByteString. Generator all-target Clippy and both signed native-name scale-zero tests pass.
These are schema/identity journeys, not full data or performance acceptance.
A new workspace check passes these components and stops at 125 runtime diagnostics;
this is not complete source/build or public binary acceptance.

Evidence: `peg-native-checkpoint.json`, `peg-native-tests-2-summary.json`,
`peg-native-statement-comparison-1.log`, `peg-native-error-comparison-1.log`,
`peg-native-clippy-3.jsonl`, `peg-native-codegen-check.log`,
`peg-native-generator-clippy-1.jsonl` and `peg-native-workspace-check-3.jsonl`
in the external `identifier-bytes-20261023` directory. Raw-byte PEG ingress, known
fallible-rendering boundaries, complete runtime/shell/corpus/C API/storage/WAL, Python
and all selected clients, and final documented performance acceptance remain open.
The uncached lower-memory policy is unchanged; `peg-native-followup.md` records limits.


The runtime continuation's native error-context foundation (2026-10-24) exposes
`Error::with_query_context_bytes` and preserves original query bytes in displayed
source lines. Valid UTF-8 uses the frozen utf8proc grapheme/width data already used by
the native tree renderer. C++'s invalid-UTF-8 line fallback assigns width one to every
byte; no replacement decoder is used. The text Error API delegates to this boundary.

**32 signed common release tests pass**, zero failures and none ignored. **6,348 exact
C++ QueryErrorContext outputs pass**, covering byte names, invalid UTF-8, multiline
CR/LF, long-line truncation, combining marks, emoji and positions inside sequences.
There are 104 frozen regression records. Common all-target Clippy with warnings denied
and codegen --check pass. This verifies the common boundary, not full runtime errors.

The same continuation began native runtime attachment option metadata, appender SQL
construction and read_file paths/hive metadata. Those runtime edits are **unverified**:
the library still stops at 99 integration diagnostics (query lifecycle/profiling,
settings, attachment paths, read_duckdb and secrets). Do not treat reduced diagnostic
counts as engine acceptance. Attached-info option maps now hold bytes; appender-generated
SQL parses bytes and its failure prefix retains native error bytes. Full public SQL,
appender/file, storage/WAL, shell, clients and performance remain pending.

Evidence: `query-context-native-checkpoint.json`, `query-context-native-tests-1-summary.json`,
`query-context-native-comparison-1.log`, `query-context-native-clippy-2.jsonl`,
`query-context-native-codegen-check.log` and `runtime-native-integration-check-4.jsonl`
in the external `identifier-bytes-20261023` directory. The native query-context API is
not yet wired throughout runtime execution; finish lifecycle/profiler consumers and
verify actual SQL errors before claiming parity. The lower-memory policy is unchanged.


The native query-state continuation (2026-10-24) stores exact bytes in FunctionClient,
prepared queries and ActiveQuery. Parsed-statement execution, logging and error context
accept byte inputs while preserving existing text callers. The profiler retains native
source text and validates QUERY_NAME when C++ assigns its VARCHAR metric; its query
header remains bytes. These central runtime edits remain **unverified end-to-end**:
the runtime library does not build yet. The fresh check reports 91 diagnostics in
database/settings/attachment handling, read_duckdb and secrets; the changed query-state,
active-query and profiler modules report no type diagnostics in that check.

The shared current_query scalar now returns a checked VARCHAR at C++'s actual Value
construction. **41 signed builtin-function library tests pass**, none ignored, including
exact query storage/ID and real scalar-kernel cases. **1,747 C++ SQL outcomes pass**
through Rust's raw parser, FunctionClient storage and the actual bound current_query
kernel; 1,602 return query bytes and 145 produce expected parser/value errors. The 72
frozen regression records pass in an additional signed test. This is parser/SDK/kernel
component evidence, not a complete Connection::query or shell journey.

The initial oracle matched 1,737/1,747. Ten NUL-comment errors differed because the
comparison omitted ClientContext's parse-error rethrow and Error::rethrown did not
sanitize NUL introduced by attached query context. The corrected rethrow reproduces
C++'s next ErrorData catch; all original cases pass and the failed log remains. Direct
QueryErrorContext formatting continues to preserve raw bytes before rethrow. A fresh
33-test signed common suite passes (none ignored), including a NUL rethrow regression.
Common/function SDK/builtins all-target Clippy and codegen --check pass.

Evidence: `runtime-query-native-checkpoint.json`, `runtime-query-sdk-tests-1-summary.json`,
`runtime-query-regression-tests-1-summary.json`, `runtime-current-query-comparison-3.log`,
`runtime-query-final-clippy-1.jsonl` and `runtime-query-native-check-4.jsonl` in the
external `identifier-bytes-20261023` directory. Full runtime query/profiler, settings,
attachments/read_duckdb/secrets, shell/corpus/C API/storage/WAL, Python/all selected
clients and documented final performance acceptance remain open. The uncached
lower-memory policy is unchanged. `runtime-query-followup.md` records scope limits.


The runtime settings/pragma continuation (2026-10-24) resolves built-in option names
from native bytes to canonical static table entries, preserving unknown names and
candidate/error metadata as bytes. Extension option matching and pragma dispatch use
byte comparisons. COPY DATABASE generated SQL and IMPORT DATABASE source/path assembly
now remain native; secret option/storage dispatch also retains native names. These
runtime edits are **not functionally accepted**: the library still fails compilation.
The latest scoped check reports 14 diagnostics, all at attachment/read_duckdb path
interfaces; no byte-name-to-text adapter was added to bypass those storage boundaries.

The separately buildable native extension-install hint helper is verified against
**13,976 actual C++ ExtensionHelper outputs**, covering 1,747 native base strings,
autoload/autoinstall combinations, and httpfs/custom extension hints. The helper keeps
the base bytes and appends the same static hint as the existing text function. SDK
all-target Clippy passes. Native-byte/text-contract and frozen C++ fixture tests are
recorded in the signed test evidence. This helper evidence does not validate runtime
SET/RESET errors, settings aliases, locking/scopes, pragma SQL or secret operations;
those require a built engine and actual SQL journeys.

Evidence: `settings-native-checkpoint.json`, `settings-hint-native-comparison-1.log`,
`settings-native-sdk-tests-2-summary.json`, `settings-native-sdk-clippy-2.jsonl` and
`settings-native-check-8.jsonl` in the external `identifier-bytes-20261023` directory.
Continue with a coherent attachment/storage/WAL/native path migration, then run runtime
settings/pragma/secret/import/COPY journeys. Full shell/corpus/C API/storage/WAL,
Python/all selected clients and final performance acceptance remain open. The accepted
uncached lower-memory policy is unchanged.


The native attachment/storage path continuation (2026-10-24) now compiles rustdb --lib.
Database/AttachedDatabase/AttachedInfo, read_duckdb paths/file lists and storage block
handles/WAL paths retain bytes. Common native_file_path converts at OS calls, using
C-string NUL termination while retaining full bytes in carriers and diagnostics.
Runtime WAL replay, checkpoint-WAL merge/removal/rename and storage opens use native
OS paths. BufferManager's temporary directory retains PathBuf internally; settings
metadata builds a checked VARCHAR at its Value boundary. No table-cache retention or
memory policy changed.

**Eight signed release persistence tests pass**, none ignored: checkpoint restart,
committed WAL replay, torn-tail recovery, checkpoint WAL cleanup, persisted indexes,
bulk insert/rollback and checkpoint-skipping commits. **One additional signed runtime
journey passes** with Unicode SSD database/attachment/column names, ATTACH/DETACH,
checkpoint, disabled checkpoint-on-close and WAL reopen. Reopened sums are [58, 49].
A signed C++ CLI performs the same journey and reports [58, 49], with a nonempty WAL
before replay. These are separate engine journeys; this checkpoint does **not** yet
prove final cross-engine checkpoint/WAL replay compatibility or raw-name public SQL.

Storage and buffer library Clippy with warnings denied and codegen --check pass.
Runtime library Clippy reports 71 diagnostics, predominantly borrow/conversion cleanup,
items-after-statements and existing fallible rendering expectations; keep it open.
The workspace all-target check stops at one benchmark Rust adapter column-name String
mismatch. New runtime source changes made after the signed journeys are documentation
and redundant PathBuf conversion cleanup; exact test snapshots/logs remain preserved.

Evidence: `attachment-native-checkpoint.json`, `attachment-native-persistence-tests-1-summary.json`,
`attachment-native-path-tests-1-summary.json`, `attachment-native-cpp-journey.json`,
`attachment-native-storage-clippy-1.jsonl`, `attachment-native-clippy-diagnostics-3.json`,
`attachment-path-native-check-4.jsonl` and `attachment-path-native-workspace-check-1.jsonl`
in the external `identifier-bytes-20261023` directory. Finish runtime lint/all-target
integration and actual cross-engine storage/WAL, then verify settings/pragma/secrets,
shell/corpus/C API, Python/all selected clients and final documented performance.
Existing temp-file display/non-Unix path behavior remains subject to audit.


The runtime lint/interchange continuation (2026-10-24) closes all 71 prior runtime
library Clippy diagnostics. Most changes are exact compiler-suggested borrow/conversion
cleanup. Profiler private map entries now store text after the existing checked VARCHAR
construction at CreateTree/MergeOperatorExtraInfo, removing unchecked Value downcasts
without moving that validation boundary. Runtime library Clippy with warnings denied
and codegen --check pass. Full runtime all-target tests and remaining fallible rendering
behavior still need verification.

A signed Rust runtime probe and signed C++ CLI verify **two-way checkpoint plus WAL
replay** on Unicode SSD database paths: C++ creates a checkpoint and nonempty WAL read
by Rust; Rust creates the same scenario read by C++. Both readers report count 3,
sum 58 and two non-NULL strings. Each source WAL is 131 bytes; the two WAL SHA-256 hashes
are identical for this scenario. Verification uses copies; original database/WAL hashes
are unchanged. This is actual cross-engine evidence for this data/schema/transaction,
not a complete storage/WAL compatibility matrix. Integer/VARCHAR/NULL and Unicode
column/data names are covered; other types/recovery/encryption scenarios remain open.

Benchmark result-column names now retain bytes in Rust and C++ adapters; its JSON
metadata keeps strings for UTF-8 and uses byte arrays otherwise. SLT result names are
native on both backends. Human-readable previews are presentation text. Existing
benchmark result_query / SLT result-file SQL still require UTF-8 names and explicitly
report unsupported metadata instead of replacing bytes. These harness limits remain
open for native-name coverage. **42 signed benchmark unit tests pass**, none ignored,
including the name metadata regression. Benchmark/SLT all-target Clippy passes. The
fresh workspace check advances to eight shell integration diagnostics.

Evidence: `runtime-lint-checkpoint.json`, `runtime-storage-interop.json`, source/copy
files under `runtime-storage-interop/`, `runtime-lint-bench-tests-1-summary.json`,
`runtime-lint-final-lib-1.jsonl`, `runtime-lint-harness-check-1.jsonl`,
`runtime-lint-codegen-check.log` and `runtime-lint-workspace-check-3.jsonl` in the external
`identifier-bytes-20261023` directory. Continue shell/C API/all-target integration,
actual runtime settings/pragma/secret/import/COPY verification, expanded cross-engine
storage/WAL, corpus, Python/all selected clients and documented final speed-memory
acceptance. The uncached lower-memory policy is unchanged.


The shell native-byte continuation (2026-10-24) is **work in progress and does not build**.
The latest shell/all-target check reports three errors: BoxRendererState still expects
String column names, and describe_table_name still returns String for two native AST
names. This count only describes compiler progress; no shell behavioral acceptance is
established. The prior verified runtime/harness/interchange checkpoint remains scoped
to its source snapshot.

Current unverified edits carry result metadata names as ByteString, add PrintStream
native-byte output for the existing layout renderers, use byte-oriented metadata
HTML/C/CSV/JSON/SQL escapes, and preserve native shell log bytes with ASCII-folded
deduplication. Prompt settings/generated text/truncation/highlight output, linenoise
prompt ingress and progress text also now retain bytes. Remaining duckbox internal
name/value/layout carriers and DESCRIBE/table metadata must be migrated coherently;
do not decode names into String to satisfy the compiler. Existing result VARCHAR
conversion still uses a lossy string_column helper and remains an open audit.

Evidence: `shell-native-wip-checkpoint.json`, `shell-native-integration-check-8.jsonl`
and `shell-native-integration-diagnostics-8.json` in external `identifier-bytes-20261023`.
Next finish duckbox/DESCRIBE native carriers, compile all shell targets, run signed shell
unit tests and exact C++ raw-output/PTY comparisons, then repeat workspace all-target
checking to expose C API/client integration. Prompt/progress/native escape behavior
also requires C++ differential verification. The full goal and accepted lower-memory
policy remain unchanged; no final shell/corpus/storage/WAL/client/performance gate is
closed by this work-in-progress checkpoint.


The shell native metadata continuation (2026-10-24) compiles all shell targets and
passes all-target Clippy with warnings denied. Duckbox layout/header names and
DESCRIBE/table/database/schema names retain bytes. Streaming metadata output uses
native PrintStream/highlight APIs; HTML/C/CSV/JSON/SQL metadata escaping is byte-based.
Prompt setting/generated/truncated text, progress, linenoise prompt ingress and log
messages retain bytes. Pivoted names validate where C++ row_chunk.SetValue constructs
VARCHARs. The batch SQL handoff no longer decodes lossily: new runtime byte statement
APIs preserve default-parser input and processed error context.

**15 signed current-source shell unit tests pass**, none ignored (development-profile
executables). The earlier 14 signed release tests passed before native SQL ingress and
the width correction. A signed release CLI passes **154/154 native metadata cases**
across list/csv/json/jsonlines/html/quote/tcl/line/column/table/markdown/box/duckbox/insert,
using Unicode, controls, invalid UTF-8 and long names. Only C++ platform internal stack
traces are normalized; raw output is retained. The first matrix passed 144/154: aligned
and duckbox widths used forgiving invalid-byte handling instead of C++ native utf8proc
traversal. The corrected analysis propagates the native decoder error and matches the
truncated-sequence width. Failed outputs are preserved.

The **768-case canonical differential suite reports zero unexpected differences**,
with three existing known differences (internal stack traces, database OIDs and invalid
argv decoding), on the native SQL-ingress release binary before the final width change.
It includes PTY cases. Do not describe that as a full final-source rerun. The corrected
binary has the new 154-case matrix and current-source signed unit tests; repeat the
complete shell acceptance suite, including upstream pytest, at final integration.

Runtime strict PEG invalid-byte ingress explicitly remains NotImplemented; text PEG
queries retain existing override behavior, while default raw parsing preserves bytes.
Existing result-value string_column/numeric/JSON width text helpers, infallible legacy
width callers and invalid-byte argv still require audit. This checkpoint is metadata
and tested ingress behavior, not complete shell parity.

Bindcheck's Rust result-name carrier/cache now preserves bytes (UTF-8 remains strings
in JSON, other names use byte arrays); its text CLI oracle path still requires audit.
Bindcheck all-target Clippy and codegen --check pass. The fresh workspace check advances
to 29 C API diagnostics in logging, Arrow, COPY and other native consumers.

Evidence: `shell-native-checkpoint.json`, `shell-native-tests-2-summary.json`,
`shell-native-cli-diff-summary-2.json`, `shell-native-canonical-diff.log`,
`shell-native-clippy-6.jsonl`, `shell-native-bindcheck-clippy-1.jsonl`,
`shell-native-codegen-check.log` and `shell-native-final-workspace-check-2.jsonl` in the
external `identifier-bytes-20261023` directory. Continue C API/client integration,
remaining raw codecs/PEG ingress, expanded storage/WAL/corpus, Python/all selected
clients and final documented speed-memory acceptance. The uncached lower-memory
policy is unchanged.


The C API native-byte continuation (2026-10-24) closes its 29 integration diagnostics
and reaches successful workspace/all-target compilation. Query/extract/prepare paths
now read native C-string bytes. Prepared parameter maps/lookup/execution retain native
identities through generic runtime maps. Logical STRUCT/UNION/ENUM member names and
aliases, C result names, Arrow schema names, table bind output names, COPY paths/options,
replacement callback names and callback log messages retain bytes. Instance cache keys
retain OS path bytes and use ASCII case folding. Remaining text-only definition/option
interfaces, Arrow view/query paths and value codecs remain audited separately.

The signed rebuilt library passes **all 30 upstream C API harness files**, with **155
test cases and 795,736 assertions**; the harness keeps its documented C++-internal
exclusions. This run used library build1. The prepared suite rerun on build2 passes
1,235 assertions in nine cases. **8,735 actual C++ C ABI outcomes match** (1,747 inputs
for each of five surfaces: query/result names, prepare/parameter/bind/execute, STRUCT,
UNION and alias). The first completed comparison passed 8,601/8,735; all 134 failures
were raw prepared names hitting BoundExpression bookkeeping's bound.to_string(). Native
bound.to_bytes() fixes the panic. **Two signed planner release regression tests pass**.

A maintained duckdb.h C test (`crates/capi/tests/native_names.c`) passes seven name
journeys on both libraries, including native result names from a real table-function
callback. Three invalid native path cases are rejected by both C APIs, preserve original
name bytes in errors, and never return an in-memory handle. C API/planner all-target
Clippy with warnings denied and codegen --check pass. Export inspection finds all
**546 duckdb.h functions** and no missing header exports; C++ has 547 duckdb_ exports,
with **duckdb_adbc_init** the missing additional entry point at that recorded snapshot (implemented in the later metadata checkpoint).

The original raw ABI collector aborted in C++ while reading an invalid ENUM dictionary
value: duckdb_enum_dictionary_value materializes a Value and throws across the C ABI.
An exception-aware C++ probe plus Rust accessor audit records **1,613 matching returns
and 134 real C++-exception/Rust-return gaps**. These are not counted as passing ABI
outcomes. Their public failure semantics remain unresolved; do not hide them or label
complete parity. The Python ctypes scripts are verification tools, not Python bindings.

Evidence: `capi-native-checkpoint.json`, `capi-native-upstream-summary.json`,
`capi-native-abi-summary.json`, `capi-native-enum-audit.json`, `capi-native-exports.json`,
`capi-native-invalid-paths-summary.json`, `capi-native-planner-tests-1-summary.json`,
`capi-native-final-clippy-1.jsonl`, `capi-native-codegen-check.log` and
`capi-native-final-workspace-check-7.jsonl` in the external `identifier-bytes-20261023`
directory. Existing text-only callback definitions, remaining Arrow/query/value codecs,
ENUM failure semantics, ADBC, strict PEG native ingress, final unit/corpus/shell/storage/WAL,
Python/all selected clients and final performance acceptance remain open. No table
caching or memory policy changed.


The ADBC core continuation (2026-10-24) adds the frozen C structures with 13 measured
layout assertions, database/connection lifecycle and options, manual transactions,
statement prepare/execute/result/parameter schemas, streaming-result ownership and
Arrow batch/stream parameter binding. Preparing/executing another query or releasing
the connection buffers unread result batches; starting a query does not eagerly buffer
its results. Single-batch streams transfer input ownership and return independent schema
copies, preserving nested fields, dictionaries, native names and binary metadata.

**Seven signed C API library tests pass**, none ignored (six new ADBC regressions plus
one existing Arrow test), using real engine queries. Three corresponding C++ public-ABI
journey families pass. The legacy error-prefix canary, short option buffers, manual
commit/rollback, parameter row limit and exact interrupt-message classification are
covered. C API all-target Clippy with warnings denied, complete workspace/all-target
checking and codegen checking pass. These are scoped internal-core results.

**duckdb_adbc_init remains unexported.** Initializer wiring/version-prefix bounds,
ingestion and statement options, connection metadata/statistics, 1.1 error details,
deferred stream errors, upstream ADBC tests and actual driver-manager loading are still
required. No generic unsupported callbacks were published to claim a complete driver.
Python and every selected client, the existing ENUM failure gap and final full
unit/corpus/shell/storage/WAL/performance acceptance remain open. The uncached memory
policy is unchanged. Evidence and source hashes: `adbc-core-checkpoint.json` in external
`identifier-bytes-20261023`; detailed inventory: `docs/adbc.md`.


The ADBC ingestion/native appender continuation (2026-10-24) stages typed options and
all four ingestion modes, including temporary targets, explicit catalog/schema lookup,
affected rows and representative frozen error cases. Native table description, appender
lookup, selected columns and query-appender SQL/name/CTE input retain bytes. The first
expanded public C test exposed a join-statistics expression.to_string() panic during
selected-column flush; native to_bytes comparison fixes it. The optimizer regression,
seven-name C journey on both libraries and 1,747 complete C ABI journeys pass. Every
matrix journey exercises native catalog/schema/table/column/CTE names and returns 49.

Eleven signed library tests pass, none ignored (nine C API, two optimizer), and five
C++ driver-ABI journey families pass. Three affected upstream C API files pass 16 test
cases and 615,708 assertions against the rebuilt release library. C API/runtime/optimizer
all-target Clippy with warnings denied and workspace/all-target compilation pass. A C++
option comparison caught Mac negative-NaN spelling; native %f formatting now matches
C++ for both NaN signs, finite numbers, infinity and negative zero. Failed comparison
and appender backtrace evidence are preserved. No failing assertion was removed.

ADBC metadata/statistics, 1.1 error details/deferred stream errors, catalog/schema option
Value boundaries, initializer prefix bounds, full upstream ADBC and actual driver-manager
loading remain open; duckdb_adbc_init is still unexported. Python/all selected clients,
ENUM failure semantics and final unit/corpus/shell/storage/WAL/performance acceptance
remain required. No table caching/memory policy changed. Evidence and exact source
hashes are in `adbc-ingest-checkpoint.json`, with scope in `docs/adbc.md`.


The ADBC metadata/initializer continuation (2026-10-24) implements object/table metadata,
dense-union info/statistics, typed rich errors and ErrorFromArrayStream. Catalog/schema
option reads now use C++'s query/Value boundary. All 54 frozen callbacks are wired into
versioned duckdb_adbc_init; legacy prefix canaries/guard pages and untouched slots pass.
Export sets now match 547/547. Thirteen signed C API tests, seven C++-ABI probe families
on both libraries, and both cancellation/recovery cases pass. Actual Apache Python ADBC
driver-manager loading passes 12 journey comparisons; 13 direct metadata/PyArrow cases
also match with full Arrow validation. The C++ reference build reports v0.0.1 and Rust
v1.5.6: each info version matches its own core callback, and only those verified labels
are normalized. Initial failed version/deferred-error comparisons remain preserved.

The current rebuilt library passes all 30 upstream C API files (155 cases, 814,544
assertions in this run, unchanged private-C++ exclusions). C API all-target Clippy and
workspace/all-target compilation pass. The 64-case upstream ADBC suite is still unrun;
complete its helper adaptation through Rust/native public APIs without a C++ engine
fallback. Broaden native metadata/errors and lifetime/type/interchange cases, then
continue Python-first and all selected clients. ADBC client probes are not the DuckDB
Python package. Final full engine/corpus/shell/storage/WAL/performance acceptance and
the existing ENUM gap remain open. No table caching policy changed. Exact evidence and
source hashes are in external `adbc-metadata-checkpoint.json`; scope: `docs/adbc.md`.


The full upstream ADBC continuation (2026-10-24) passes all 64 frozen cases/3,040
assertions on both Rust and C++, preserving every case/assertion. The opt-in native
Rust test bridge replaces private C++ helper access; the Rust runner never links the
reference bridge/engine. Image checks enforce one selected DuckDB library. Shipping
artifacts are rebuilt without the bridge and retain 547 duckdb_ exports, no test hooks.
Reference calibration fixed helper stream-identity and nested getter issues. The first
Rust run's sole failing case exposed missing SELECT-containing MULTI preprocessing;
PIVOT enum creation and SELECT now unpack before extracted-statement preparation. The
public C regression passes both libraries; two signed runtime regressions pass, including
native byte identifiers. Non-SELECT multi/pragma/transaction-policy extraction remains
an explicit broader audit, not silently declared complete.

The restored shipping library passes 30 upstream C API files (155 cases/706,158
assertions in this run), 13 signed C API unit tests, default/test-feature Clippy and
workspace/all-target checking. No source assertion was removed; failure logs and the
first test library are retained. Evidence/source hashes: `adbc-upstream-checkpoint.json`
on the SSD; runner documentation: `scripts/adbc-tests/README.md`. Continue Python-first
and all selected language clients, broad core/native/fuzz/lifetime coverage, ENUM/PEG/
codec gaps and final engine/corpus/shell/storage/WAL/performance acceptance. No table
caching or accepted speed-memory policy changed.


The Python foundation continuation (2026-10-24) pins duckdb-python v1.5.6 commit
802a345bb627435d2a05d63cb74454fa98b60b5e and inventories 414 native stub surfaces plus
frontend/value/packaging requirements. A real Rust/PyO3 extension and installable duckdb
wheel now exist, linking the Rust runtime directly. The initial signed release wheel
passes seven upstream tests; current signed development-wheel evidence is 42/42 strict
C++ outcomes and 51 passed/50 failed in the full selected 101-test cohort (C++101/101,
no skips). No failed test was removed or normalized. Fixes include >128-bit integer
errors, negative timestamp-ns truncation, aware TIME, session/pytz timezone conversion,
parent/cursor closure, default recreation and fetch-after-close errors. Database pooling
uses weak references and cursor fetching remains chunk-based; no table cache introduced.

All failures and initial artifacts are preserved. The next Python priority is relations
(sql/query/table and lifetimes), which currently block many dictionary tests, followed
by host interchange, expressions, UDF/replacement scans and the rest of the inventory.
Full upstream Python, remaining clients and final core/native/storage/WAL/shell/corpus/
performance acceptance remain open. Evidence: python-bindings-20261024/
python-foundation-checkpoint.json; implementation scope: docs/python-bindings.md.


## Secret lifecycle checkpoint (2026-11-01)

Signed development1135 and native C++934 match all644 SQL and84 file-presence
observations across48 cases per engine: disconnect, interruption, invalidated
transactions and actual WAL-open COMMIT failures. Audit1146 preserves actual zero
process exits and before/after manifest authentication. The first control's
legacy failed-commit label means rollback-on-COMMIT after an invalidated INSERT;
1145 separately proves actual COMMIT I/O failure. See docs/secret-lifecycle-parity.md.
Concurrent credential refresh remains explicitly unverified; custom C++ provider/
serializer APIs stay within the documented C++ binary-extension boundary.
Prepare a common-source release candidate for the required final gates; do not
combine component receipts into final acceptance. No memory/cache policy change.


## Optimized release candidate1154 (2026-11-01)

Source1147 is frozen separately on SSD; optimized build1148 actually succeeds.
Signed/authenticated release1154 and separate testtools1154 retain feature-free
547-export C API. Current CAPI1155 passes30files/155cases/794716assertions;
upstream shell1161 matches393pass/2skip on both engines. Differential1156 retains
raw exit1: exactly four source-ID output differences are independently reviewed
1159, plus one existing native-frame exception, no other differences in768cases.
Full4870 paired SQL1158 is live under serial parent1161. Missing optional inet
in the private autoload repository produces a preserved C++ fixture failure1168;
it needs later disposition, not an in-place verdict rewrite. Current Go/Swift
recipes1163–1166 are prepared and unstarted; remaining full goal gates stay open.
See docs/release-candidate-20261101.md and .context/corpus-resume-state.json.
These post-build documentation edits do not alter the immutable source1147 used
by the running corpus and prepared client scripts. No engine/memory/cache change.
