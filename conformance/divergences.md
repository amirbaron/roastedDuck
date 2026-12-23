# Conformance divergences and open defects

Corrected candidate status (2026-11-03): source2078 fixes an index-publication race that could omit committed rows from indexed results. The old Linux ARM artifact failed the unchanged concurrent-index test in14/30 replays; corrected signed2080 passes30/30, with3/3 C++ controls. A controlled storage regression fails on old code and passes after the fix; all10 storage constraint/index tests and strict checks pass. Corrected macOS2088 passes the six focused control groups (1,893 records per engine) and110,464 CAST/TRY_CAST queries per engine. Fresh full SQL and all remaining release gates are still pending. Source1959/core1961/Linux2005 are retired from final acceptance; older results below retain their historical scope. The fix adds no cache or query-memory budget. Physical iOS execution remains unverified because no device is available; it is not waived.

Every raw SQL verdict is retained. The documented applicability boundaries below
cover private C++ extension ABI tests and tests whose expected OOM does not occur
under Rust's lower-memory execution. Stable C ABI extension loading remains a
required feature. Open defects and unverified release gates are not exclusions.
Third-party native crypto is allowed; the DuckDB engine must remain Rust.

Current correctedsource1337/release1344 fullRust1355 is complete:4826pass/30skip/
14documenteddivergences, zero crash/timeout/resourcekills. The completed exactC++934
baseline1302 has4839pass/30skip/1knownreferencefailure. All30skip IDs/reasons match;
the only change from Rust1292 is spillcleanup fail->pass. All rawverdicts are
retained in review1356. Its reviewedgate permits finalnative/clientverification
only; it does not complete required unit/client/platform/storage/performance gates.

## Hash-join spill cleanup: corrected current-source corpus

Current full1302 source1292/signed1295 fails the original
`test/sql/outofcore/leftover_temp_files_issue_6420.test_slow` at its final
`DROP TABLE ans` check: `duckdb_temporary_files()` remains nonempty. C++ passes.
This is a functional defect, not a lower-memory or extension-ABI exclusion.

Live source now explicitly releases operator and pipeline source states after
tasks drain, even when a completed worker briefly retains shared task metadata.
The deterministic regression holds that metadata alive while checking data
release. Before1336 preserves the old implementation with only the new test;
after1337 changes exactly two production files. Unit proof1352 now verifies actual fresh compiler success, strict signing and
pinned authentication for old-fail/new-pass, plus all16 execution-library tests.
The first after1338 control reused a stale before executable and is preserved as
invalid evidence; dedicated fresh target1346 supplies the valid corrected result.
The original unmodified SQL case now passes three Rust runs on signed1344; the
five original paired lifetime cases and CAPI155 also pass (audit1357). Full1292
retains its raw failure; all4870 correctedRust originals now complete in1355. Its reviewedgate permits
final unit/client/platform/storage/performance verification; these remain open.

## Temporary-directory defect: verified component, final sweep pending

`test/sql/tpch/dbgen_error.test` is not a lower-memory waiver. The temporary-file
manager used recursive directory creation, whereas C++ `LocalFileSystem::CreateDirectory`
creates one directory and fails when its parent is missing. The old Rust run left
`.unrecognized_folder` behind; its birth time matches that run, and the shared root
then changed the conditions for a later C++ run of the test.

Frozen source226 now creates only the requested directory, requests Unix0755
subject to umask, and formats OS errors/errno and existing-file errors like the
observed C++ controls. Signed before185 fails the missing-parent regression;
fresh signed227 passes21 unit and11 integration tests under umask000, Clippy and
formatting. Public before222 confirms the original parent/mode/error differences.
Fresh signed native228 passes all155 C API cases. Exact public229 matches five paired filesystem scenarios (ten executions), including raw errors/errno and umask000/022/077 modes. Original
unchanged SQL230 passes both engines in fresh separate roots without creating
parents. The full corrected-artifact SQL260 collection now passes this case on
both fresh roots336, with all original fixture/native checks stable342. Remaining
core/client/platform/performance release gates remain open.
Original failures and the polluted root are preserved; full verification must use
fresh separate engine roots and unchanged SQL/data inputs.

Evidence: external `platform-matrix-20261029/` observations181–184, source185/186,
fresh fixtures191, before188/222, source226 and unit227. Failed190 formatting and
219 cached-old-binary evidence remain unmodified; clean221/227 replace those as
unit proof. Original SQL and the conformance passing list have not been changed;
independent unit/client regression coverage has been added.

## Leaner than C++

These tests assert that DuckDB runs out of memory or spills to disk at a given limit.
rustdb fits the same work into less memory, so the expected error or spill never
happens. Preserve these lower-memory behaviors; final performance acceptance follows
`docs/performance-acceptance.md`, with coupled speed/memory measurements and
individual query outliers. Exact independent speed, memory or spill parity is not
a requirement.

| test | asserts | rustdb |
|---|---|---|
| `test/issues/internal/test_5457.test` | `EXPLAIN SELECT 42` fails under `memory_limit='300KiB'` | explains it within the limit |
| `test/sql/json/issues/read_json_memory_usage.test` | `read_json_objects` with 8 threads runs out of memory under `memory_limit='50MiB'` | reads the file within the limit |

## C ABI extension bridge: implemented components, final verification pending

Layout/signature checkpoint430 adds ten independent C layout compilations across
all five required target slices for the404-field v1.2.0 prefix and546-field full
table. Official core-signed inet bytes are accepted and a one-bit mutation rejected
with unsigned/community permissions disabled. Rust's data-only test explicitly
allows platform metadata mismatch to validate a Linux file on macOS; no downloaded
code ran. These do not close signed-C-ABI runtime or final platform/client gates.

Shared-library checkpoint420 adds actual public C API INSTALL/LOAD control402
and exact metadata-error408/initializer-error418 comparisons with C++ oracles.
It fixes validated string-option boolean handling, required .info mode fields and
initializer error categories. Workspace/all-target strict Clippy419 passes. These
remain development components; broad signed/version/lifetime/ABI/platform/client/
release/performance acceptance is still open.

Implementation checkpoint: the live bridge now passes native macOS SDK control360
for explicit unsigned loading (scalar/NULL/vector/repeated LOAD/catalog/reconnect,
two independent databases) and rejects the fixture with unsigned loading disabled.
Signed native unit355 passes independent OpenSSL signature/tampering/trust and
version checks; workspace/all-target strict Clippy361 passes. These are development
components. Initial local INSTALL now also passes signed native379 and exact C++
.info bytes373; latest workspace Clippy382 passes. Initial force/origin/gzip/permission-mask controls now pass385/391, matching file
modes0666 filtered by umask and directory0755 filtered by umask393; workspace
Clippy392 passes. Broader metadata/signature/lifetime controls and
shared-library/selected-client/platform refreshes,
complete metadata/signature/lifetime controls and final common-source release/
performance gates remain open. Source226 receipts remain before-image evidence.


The signed pure-C control341 passes on C++1 and fails on Rust228. It targets the
stable C_STRUCT API v1.2.0 using the original public extension header, with no
C++ engine symbols or linked-engine dependency. C++ loads the callback and returns
12/7/0/NULL, sums twenty vector inputs to330, permits repeated LOAD and reports
the extension as loaded. Rust returns Not implemented while loading the file and
the function remains absent. This is distinct from the C++ binary ABI exclusion
below and is not an accepted exception.

The synthetic fixture explicitly enables unsigned extensions; project content
signatures authenticate its compiled payload before loading and authenticate both
selected engines and the plugin again afterward. All actual native images match.
The source audit325 finds all546 extension-table function names already among the
547 shipping exports, but that alone does not provide the missing loader/access
bridge or prove C struct layout. Uncompiled design333 records dependency,
context ownership, signature, catalog, lifetime and version requirements.

The first control322 failed compilation323 before loading because its callback
needed an earlier DUCKDB_EXTENSION_EXTERN declaration. Corrected337 adds only that
declaration; original failures remain. Bounded control340/pipeline341 then compile,
sign and execute successfully as an oracle comparison. It confirms a defect,
not parity completion. No reference failure occurred in successful341.

Further source226 client/platform builds were deferred321/343 before execution.
Implement the C-ABI path, freeze a fresh integrated candidate and rebase required
final gates, retaining default signature enforcement and the lower-memory policy.
Evidence: external `platform-matrix-20261029/{capi-extension-control-pipeline-341/,
full-corpus-and-cabi-gap-audit-342.json,old-client-queue-deferred-343.json}`.

## Private C++ extension ABI boundary

The suffix `.duckdb_extension` alone does not identify an unsupported extension.
The boundary is the C++ ABI tied to DuckDB's internal C++ objects. The demo
binaries used by these tests use that private ABI; Rust preserves their explicit
unsupported-load verdict. This does not exclude portable C ABI extensions,
signature/version validation, INSTALL behavior or C API callbacks from the goal.

These 26 files of DuckDB 2.0.1 load the demo binaries, and each one stops at that `LOAD`:

- `test/extension/concurrent_load_extension.test`
- `test/extension/consistent_semicolon_extension_parse.test`
- `test/extension/explicit_extension_schema_testing.test`
- `test/extension/install_extension.test_slow`
- `test/extension/load_extension.test`
- `test/extension/load_extension_capi_v2.test`
- `test/extension/load_test_alias.test`
- `test/extension/loadable_parser_override.test`
- `test/extension/local_extension_coverage.test`
- `test/extension/reset_global_extension_option.test`
- `test/extension/test_add_grammar_extension.test`
- `test/extension/test_alias_point.test`
- `test/extension/test_custom_type_modifier.test_slow`
- `test/extension/test_custom_type_modifier_cast.test`
- `test/extension/test_extensible_filter.test`
- `test/extension/test_function_args_kwargs.test`
- `test/extension/test_function_named_args.test`
- `test/extension/test_loadable_dialect_extension.test`
- `test/extension/test_loadable_grammar_extension.test`
- `test/extension/test_loadable_optimizer.test`
- `test/extension/test_tags.test`
- `test/extension/volatile_aggregate.test`
- `test/extension/window_extension.test`
- `test/sql/extensions/aliasing.test`
- `test/sql/extensions/load_use_extension_one_query.test`
- `test/sql/extensions/quack_peeling.test`

`load_extension_capi_v2.test` and one step of `local_extension_coverage.test` load `cpp_api_demo`,
which is built against version 2 of the C API (`duckdb_v2.h`). DuckDB still changes that interface,
so it is not ported yet. The other demos use the private C++ classes.

## Uninitialized reference VARIANT padding

C++ 1.5.6 can include uninitialized bytes in a VARIANT BLOB when a NULL
primitive follows a non-NULL value during conversion. Its primitive converter
retains the previous payload size and advances the NULL row's offset without
writing those bytes. Public raw `hash(v)` consequently depends on allocator
contents for these inputs. Two identical native C++ processes differ in 423
of 5,000 hashes; the physical probe verifies that all differences from Rust
are confined to eight unused BLOB bytes after the final VARIANT_NULL entry.
Logical payloads/metadata match, and every normalized hash matches across both
C++ repeats and Rust. Rust initializes unused bytes and does not reproduce
process memory contents.

This exception is limited to raw hashes of those undefined padding bytes.
The 55 defined-value hash controls, a separate 5,000-row fully initialized
VARIANT workload's raw hashes, and logical grouping/join results match C++
literally. The original failed raw comparison remains preserved rather than
being normalized away. Evidence: external
`nested-hash-parity-20261027/{physical-2/padding-verification.json,
public-hashes-1/differences.json,public-hashes-2/verification.json}`.

## Reference constant state vector in ordered C API aggregates

DuckDB1.5.6's sorted aggregate fallback passes a CONSTANT_VECTOR to the underlying
update callback when no simple-update callback exists
(`src/function/aggregate/sorted_aggregate_function.cpp`). Its C API wrapper
(`src/main/capi/aggregate_function-c.cpp`, CAPIAggregateUpdate) reads that vector
with FlatVector::GetDataUnsafe without flattening the state pointers. The public
C callback receives a row count greater than one and an invalid state array.
In three20-row controls on the frozen build, state0 is valid and state1 is NULL.
A checked callback reports an error before dereferencing the invalid state.

The exception concerns the reference result oracle for multi-row argument-ordered
C API aggregates. Rust supplies valid repeated state pointers and verifies the
independent sums190/190,190/380 and190/190 for aliases, different updates and different
extra-data controls. Physical and serialized plans match C++ for all three.
Single-row ordered calls exercise the defined C++ path and match values/names/plans
literally. The50 paired native acceptance controls and three checked reference
fault controls are reported separately. Existing SQL tests/ratchets are unchanged.
Evidence: external `aggregate-equality-20261029/{before-6/,before-7/,
ordered-state-1/verification.json,native-matrix-1/verification.json}` and
`docs/aggregate-equality-parity.md`.

## Reference concurrent metadata failure

Native Mac ARM64 C++1.5.6 source-built reference934 also fails this original file
in current full1302 with `optional_ptr<CatalogEntry>::CheckValid()` unset. Current
audit1330 retains its raw verdict; native C++ unittest controls969/1257 reproduced
the mechanism independently. The current Rust full verdict is not yet available.

The earlier frozen Intel C++1.5.6 build fails
`test/sql/parallelism/interquery/concurrent_append_metadata_queries.test_slow`
with an unset optional catalog-entry pointer while concurrent threads create/drop
tables and query `duckdb_dependencies()`. The original canonical failure is retained.
The unchanged test also fails in DuckDB's own statically linked `unittest` runner:
one case,188 of189 assertions pass, followed by database invalidation from the same
optional-pointer error. A separate oracle-adapter execution reproduces the error.
This establishes the reference fault independently of the Rust adapter for this
Intel/Rosetta configuration; it does not generalize to every C++ platform/version.

In those earlier Intel controls, Rust passes the canonical test. This is a
reference-oracle limitation, not another accepted Rust failure. No assertion, SQL input or ratchet was changed, and no retry
was substituted for the original result. Inputs and signed artifacts verify after
the controls. Evidence: external
`platform-matrix-20261029/intel-metadata-reference-classification-1.json` and
`work/apple/intel-metadata-followup-1/` under that task.


## Recovered index keys deleted in the creating transaction

A separate native diagnostic writes a transaction that inserts local rows, creates
an index over a table with existing rows, and deletes existing key `v=42` before
commit. After WAL recovery, the full table multiset correctly excludes 42, but both
frozen C++ 1.5.6 and Rust reject reinserting that key with the identical unique
constraint error (type 18). This is a shared reference limitation, not a Rust-only
behavior difference and not a passing independent-correctness control. The original
failed diagnostics remain unchanged; no SQL expectation or ratchet was weakened.
Evidence: external `art-persistence-parity-20261029/diagnostics-1/` and
`docs/art-persistence-parity.md`.

A different reference fault occurs when an unbound expression index receives later
WAL mutations and shutdown checkpoints it before binding. C++ can persist a stale
tree while discarding its WAL. Rust now retains the recoverable WAL until a binding
connection can apply the mutations. Explicit CHECKPOINT binds first. The separate
28 defined cross-engine recovery journeys pass, including repeated Rust shutdowns,
receiver writes/checkpoint and original-engine readback. The shared premature-close
failure is preserved in `expression-wal-before-4/`, rather than counted as a pass.


### Current C++ reference concurrency observations (2026-11-03)

The source1959/core1961 paired macOS corpus retains two raw C++ failures:

- `concurrent_append_metadata_queries.test_slow`: scanning dependencies dereferences
  an unset optional catalog pointer and invalidates the C++ database. This is the
  previously documented reference failure; its current worker log preserves the
  original error and native stack.
- `test_concurrent_drop.test`: one of the original 100 concurrent iterations gets a
  catalog write-write conflict while dropping `seq`, whereas the test accepts only
  the dependency error. The fresh Rust full run passes. Eight focused replays of
  the unchanged case pass on each engine. These later passes do not replace the
  original C++ full-run failure.

Both failures remain visible in the C++ totals (4,838 pass, 30 skip, two fail).
Rust's totals are 4,826 pass, 30 skip and the same 14 previously documented raw
failures. Review2022 classifies all 76 nonpasses, with no unexplained result or skip
differences. Its derived comparison maps only one exact canonical JSON input URI
between fresh fixture roots, after checking identical file hashes and all other
failure fields. No SQL, expected result or raw verdict is changed. These are scoped
corpus observations, not whole-release or performance acceptance.

Evidence is on the external SSD under
`.context/artifacts/platform-matrix-20261029/`: `macos-full-corpus-1967/`,
`cpp-concurrent-drop-diagnosis-2007/`, and `current-macos-full-corpus-review-2022/`.


## Bundled FTS/VSS installation

roastedDuck's compatible implementations of FTS and VSS ship in the engine.
Bare `INSTALL` and `FORCE INSTALL` acknowledge those bundled names without cache
writes or downloads; they do not load them. `LOAD` performs registration. `FROM`
and `VERSION` overrides for the bundled names produce an actionable error;
upgrading the engine updates their implementations. This differs intentionally
from installing independently distributed DuckDB extension binaries. Other names
and explicit file paths retain their existing behavior. See the
[developer workflow](../extensions/README.md) and [loading guide](../website/docs/extensions.md).

## Full-text search

Where roastedDuck differs from the fts extension of DuckDB 2.0.1:

- An unknown stemmer, as in `stem('duck', 'nope')`, is an Invalid Input Error. DuckDB raises an
  internal error there, after which the database cannot be used.
- `NULL` for an option of `create_fts_index` that takes a boolean is an error. DuckDB reads
  uninitialized memory.
- When several patterns of one Boolean query are invalid, the engines can report different ones. It
  depends on which part of the query plan runs first.
- `rank` can differ for documents with practically equal scores: the last bit of a sum depends on
  the order of its parts. This was one of about 4,000 random searches.

## Vector search

A graph of one thread is the same in both engines, and gives the same results. Where roastedDuck differs
from the vss extension of DuckDB 2.0.1:

- **Rows of the own transaction.** An index has no rows before they are committed. DuckDB misses them in a
  search; roastedDuck compares them one by one.
- **Rows of older snapshots.** DuckDB takes a deleted row out of the graph at once, and a transaction
  that still sees the row no longer finds it. roastedDuck keeps it until no transaction needs it. When a
  search finds rows that its transaction does not see, DuckDB returns fewer; roastedDuck searches again
  among the visible ones.
- **Joins with a condition on the inner table**, as in
  `LATERAL (SELECT ... FROM v WHERE label = 'a' ORDER BY ... LIMIT 2)`. DuckDB ends with a fatal internal
  error or ignores the condition. roastedDuck applies it as in a scan. A `LEFT JOIN` with an empty inner
  table keeps its outer rows.
- **Joins grouped by something other than the vector**, as in
  `row_number() OVER (PARTITION BY label ORDER BY array_distance(q, vec))` over a CTE of vectors. DuckDB uses
  the index and loses groups. roastedDuck computes all distances.
- **`USING hnsw` in lower case** makes an index that DuckDB never uses, because it compares the name with
  `HNSW`. roastedDuck ignores the case.
- **`min_by(x, distance, NULL)`** has the same error with and without an index. DuckDB raises an internal
  error with one.
- **`NULL` vectors and `<->` or `<=>`.** DuckDB can fail with "can not contain NULL values", depending on
  the plan, because copying a `NULL` array gives it `NULL` elements. In roastedDuck the distance is `NULL`.
- **Some WALs.** DuckDB crashes when it opens certain files that have changes of an index in the WAL,
  also files that it wrote itself. roastedDuck reads them.
- **`PRAGMA hnsw_compact_index`** sorts the nodes. DuckDB leaves the order of equal ones to the C++
  standard library, so the graph can differ after it. With a stable sort in DuckDB the graphs are equal.
- **Space in the file.** DuckDB does not free the blocks of the index's old version when it writes a new
  one. roastedDuck does.

Both engines ignore the `OFFSET` of a search that uses the index, and both can return fewer rows than the
`LIMIT` when parts of the graph cannot be reached.

## `EXPLAIN CREATE INDEX`

`EXPLAIN CREATE INDEX` shows only `Create Index`, for every type of index. DuckDB also shows the scan,
filter and sort below it. roastedDuck reads the table inside the operator that creates the index. The
index and the errors are the same.

## Autoloading a bundled extension needs no install

roastedDuck's compatible implementations of httpfs, json and the other bundled
extensions are part of the engine. With `autoload_known_extensions` on, a
function, file scheme or setting of such an extension loads it directly. That
includes `SET`, `RESET` and `current_setting()` on an extension's setting, as in
DuckDB. No repository is contacted and nothing is written to the extension
directory.

Four unchanged HTTPFS originals assume the opposite, as their header states:
the extension is "available in the LOCAL_EXTENSION_REPO and NOT linked into
duckdb statically". Each first points `autoinstall_extension_repository` at a
repository that does not exist and expects the autoload to fail with
`Extension Autoloading Error: An error occurred while trying to automatically
install the required extension`. In roastedDuck that statement succeeds, so
`test/extension/autoloading_base.test`, `autoloading_current_setting.test`,
`autoloading_load_only.test` and `autoloading_reset_setting.test` fail at that
line. Every statement before it matches. The same tests pass on the C++ oracle
with a staged local repository. `test/sql/extensions/version_is_valid_httpfs.test`,
which autoloads through a setting without expecting an install failure, passes
on both engines.

This is the same intentional difference as the bundled FTS/VSS installation
above: an install step that has nothing to install cannot fail for want of a
repository. Evidence:
`.context/artifacts/popular-extensions/qv-fable-1/d-regression-1/autoload/`.

## Excel workbooks

Where roastedDuck differs from the excel extension of DuckDB 2.0.1:

- A control character in a string is written as `_x0001_`, the form Excel uses. DuckDB writes
  the character itself, which XML forbids, so no program can open the workbook. Neither
  engine turns `_x0001_` back into the character when reading.
- Dates in a workbook with the 1904 date system are read correctly. DuckDB ignores the flag and
  returns dates four years too early.
- A string with leading or trailing whitespace is marked `xml:space="preserve"`. Without the
  mark, which DuckDB leaves out, a program may drop the whitespace.
- `NULL` for `sheet` or `range` is a Binder Error. DuckDB raises an internal error.
- An invalid shared string index is an IO Error. DuckDB reports `unordered_map::at: key not
  found`.
- XML errors have no line and column.
- A cell whose style names an undefined custom number format is read as a number. DuckDB skips
  the style, which shifts the styles after it.
- The relationship namespace of `xl/workbook.xml` may have any prefix. DuckDB only finds `r:id`.

`text` and `excel_text` give DuckDB's text, also where that is odd: `text(-0.4, '0')` is `-0`.
They differ where DuckDB's text is garbage or it fails:

- Negative numbers with a text format: `text(-5.5, '@')` is `-5.5`. DuckDB returns `+.,&`.
- Counts of 2³¹ and more, as in `text(29643.75, '[s]')` or a fraction without a whole number.
  DuckDB prints them as negative numbers.
- Numbers near the end of the range, such as `text(1e300, '0')`, have all their digits. DuckDB
  writes past a buffer.
- `*é` and `_é` take the whole character. DuckDB takes its first byte and returns invalid UTF-8.
- Fractions of `-0.0` and `NaN` start with `0` and `NaN`, in DuckDB with `-0` and `nan`.
- A format that DuckDB fails on is an Invalid Input Error. There it is an internal error, after
  which the database cannot be used. Formats over 65,535 bytes are rejected too.

## Avro files

Where roastedDuck differs from the avro extension of DuckDB 2.0.1:

- `COPY ... TO` also writes `TINYINT`, `SMALLINT`, `UTINYINT`, `USMALLINT` and `UINTEGER` (as
  `int` or `long`) and `TIMESTAMP_S` (as `timestamp-micros`). DuckDB raises a Not implemented Error.
- `TIMESTAMP_MS` is written correctly. DuckDB writes the milliseconds under a schema that says
  microseconds, so 2024 becomes January 1970.
- `METADATA` cannot set `avro.schema` or `avro.codec`, which would make the file unreadable.
- `FIELD_IDS` entries without `__duckdb_field_id` are accepted. DuckDB raises an internal error.
- A decimal with more digits than its precision is an error when read. DuckDB returns garbage.
- The logical types `local-timestamp-micros` and `local-timestamp-nanos` can be read.
- Schemas over 64 KB can be read. DuckDB never finishes reading the header.
- The files of a partitioned write are named like `data_0.avro`, in DuckDB `data_0.`.
- Some error messages differ: an empty file is an `Incorrect Avro container file magic number`,
  in DuckDB an empty message.

## Azure requests

A scan of one Parquet file sends three `HEAD` requests, where DuckDB 2.0.1 sends four: DuckDB
opens the file twice for the scan. `test/sql/azure.test` of the azure extension expects the exact
number. `scripts/azure-tests/upstream_cloud.py` checks the rest of that file in a copy that
expects three.

## HTTP and S3 requests

Where roastedDuck differs from the httpfs extension of DuckDB 2.0.1:

- **`NULL` for `s3_url_style`, `httpfs_client_implementation` or `httpfs_connection_caching`** is
  refused. In DuckDB it raises an internal error, after which the database cannot be used.
- **A writer that is dropped before it is closed** aborts its multipart upload. DuckDB leaves the
  parts in the bucket, where they cost money until a lifecycle rule removes them.
- **Parts are uploaded while the writer goes on.** When one fails, the next write or the end of
  the file reports it. In DuckDB the write that filled the part does.
- **A large write is split** into parts of the planned size. DuckDB sends it as one part.
- **Two writes at a time** to one file take turns. When the second one is at a wrong offset, only
  that one fails. In DuckDB both do.
- **Header names are sent in lower case**, also those of `EXTRA_HTTP_HEADERS`. They mean the same
  in any case.
- **An empty `ca_cert_file`** only stops HTTPS. In DuckDB it stops plain HTTP as well.
- **`httplib` keeps `ca_cert_file`** when HTTP redirects to HTTPS. DuckDB forgets the file there, and
  refuses the server that the file vouches for.
- **`connection_cache_hit` in the log** means that a request used an open connection. DuckDB also
  writes it when it has to connect again, because the server closed the connection.
- **`EXPLAIN` shows `sum_no_overflow`** for a Parquet file whose statistics rule an overflow out.
  DuckDB only uses the faster sum for tables.

## Quack

Where roastedDuck differs from the quack extension of DuckDB 2.0.1. The first group was seen
with both engines; `scripts/quack-interop.py` names the ones it meets.

- `duckdb_columns()` and `SHOW ALL TABLES` list the columns of a server's views. DuckDB lists
  the views, but not their columns.
- `COPY FROM DATABASE q TO memory` copies a server's tables. DuckDB has no plan for more than
  one scan of a server in a statement that writes, and fails.
- `quack_stop` ends the server's connections too. In DuckDB, a client that is connected can go
  on with a server that was stopped.
- `quack_connection_id` returns the connection for every row. DuckDB sets the first row only, and
  the others hold what was in memory.
- A prepared statement that reads from `quack_serve` and the like does its work each time it
  runs. In DuckDB it does so once, and returns no rows after that.
- The options in `duckdb_databases()` come in the order of the statement. DuckDB's order is that
  of a hash table.
- A statement goes to the server once. If the connection breaks before the answer, it fails, and
  may have run. DuckDB sends it again if the connection was in use before, so that an `INSERT` adds
  its rows twice, and a `COMMIT` that worked is reported as failed. To need no second try, a client
  opens a new connection shortly before the server would close an idle one.
- Messages that make no difference when they arrive twice, such as those for a new connection, for
  rows, or with numbered batches, go again up to three times in two seconds if the server closes the
  connection without an answer, or answers 429 or 503. DuckDB fails at once after a 429 or 503.
- `PREPARE` and `EXPLAIN` of an `INSERT` that the server runs as a whole insert its rows, in both
  engines. The first `EXECUTE` returns the result of that. Each further one inserts the rows again,
  but not in DuckDB.
- `enable_external_access = false` also stops clients that pin a certificate. DuckDB checks the
  setting for the others only.
- The server refuses types that are nested more than about 2,000 levels deep. DuckDB's parser stops at
  1,000 (`max_expression_depth`), and its clients and servers crash now and then from about 600 on.
- Text from the other side that is not valid UTF-8 is an error. DuckDB finds it only when it stores
  the text.

These follow from the source of the extension:

- `extra_http_headers` of a secret are sent with a pinned certificate too. DuckDB's client for
  that case ignores them.
- An interrupt ends every wait for the network, and the query at the server with it. DuckDB
  looks for one between the messages. If a `COMMIT` failed or was interrupted, a `ROLLBACK`
  follows, so that the server does not keep the transaction.
- A client reads large batches ahead only as far as they fit into
  `quack_server_stream_buffer_bytes`, 256 MiB. DuckDB reads as many as it has threads for, four
  per core, of 32 MiB each.
- The server refuses rows of an `INSERT` whose types are not those of the statement, and requests
  that claim to be larger than what a client without a connection may send.
- Closing a connection that ran `CONNECT` with an address detaches the database it made for that.

As in DuckDB, two statements that run at the same time over one attached server share a session
there. The second waits until the first has its first rows, and then ends what is left of it. If the
first was not done, it fails with `Result has been closed`, or with `No active data stream` if it was
sending rows. DuckDB can also end it earlier, with `superseded by a new query`. Attach the server twice
to run both.

## PostgreSQL

Where roastedDuck differs from the postgres_scanner extension of DuckDB 2.0.1.

**A query that the server runs** returns what it would return on local tables. DuckDB sends the
same queries, but in these cases gets other rows from the server than it would make itself:

- `NaN` in a column that is read as `DECIMAL` is NULL. The server takes it for the greatest number.
- `/`, `round`, `pow`, `sign`, `sin`, `cos`, `tan`, `epoch` and casts to `DECIMAL` or `TIME`
  with infinite, NaN or -0 arguments; `FLOAT` with a number of another type, which is a `DOUBLE` for
  the server; `round(2.675, 2)`, which is 2.67.
- `avg` of exact numbers and `stddev` of large ones, of which the server only keeps about 16
  or fewer digits; `corr` and `regr_slope` of equal values, which are NaN; `median` and
  `quantile_cont` between infinite values.
- Dates before the year 1, their text, and `decade`, `century` and `millennium` in `date_trunc`
  and `date_diff`; parts of infinite dates, which are NULL; `epoch_ms`, which rounds.
- `greatest` and `least` of intervals. DuckDB sends them; they run here, because the result here is
  in another form than any of the arguments.
- `trim` without characters, which removes the spaces of Unicode but no tabs. `lower` in a database with
  an ICU locale runs here.
- `VARCHAR` to integer casts with a fraction or an exponent.
- Whether a row of NULLs `IS NULL`: for a composite value of the server it is, for a STRUCT
  it is not.
- `count_if` without any value, which is NULL. DuckDB gets 0 from the server.
- `SMALLINT` arithmetic that overflows. It is an error here, and an `INTEGER` for the server.
- Operands of set operations with different types, aliases for the columns of a table without one for the
  table, and a CTE with the name of a table that is used next to it.

In these cases both engines send the query, and the result can differ from that on local tables:

- Numbers beyond the range of a type can be an error of the server (`value out of range:
  overflow`, `bigint out of range`), where the result here is infinite or a larger type. The
  other way round, a sum of `DECIMAL(38)` that is too large is an error here only.
- Of intervals that are equal, as `1 day` and `24:00:00`, any can stand for a group.
- The last digits of `stddev`, `covar_pop`, `corr` and the like differ, as the formulas do. `var_pop`
  of a single `NaN` is `NaN` from the server, and 0 here.
- In the totals of `GROUP BY ROLLUP` or `CUBE`, a constant with a type that is grouped by is NULL
  from the server, and the constant here.

**Scans and filters**

- `rowid IS NULL` and other filters on the row id are applied here. DuckDB sends some as `WHERE FALSE`.
- A filter on a column of a type that is read as text, such as `inet`, compares that text.
- A filter that is only there to save time is left out if it cannot be written in Postgres SQL. DuckDB
  leaves out the ones next to it as well.
- In the text protocol, structs and arrays with quotes, NULLs or commas in them, and `-inf`, have
  the values that the binary one has.
- `LIMIT` on a `postgres_query` whose text has one, and results with two columns of the same name,
  work.
- Two statements over one connection take turns. In DuckDB the second one can end a `COPY` that is
  still read, and the first one fails.
- A statement that changes a table and reads several others reads all its rows first, so it cannot
  see its own changes.

**Writes**

- An `INSERT` that is written as text has the time zone of a `TIMESTAMP WITH TIME ZONE`, and
  quotes for `nan` and `inf`. Lists of strings in a text `COPY` have quotes where they need them.
- An `UPDATE` or `DELETE` that does not run at the server as a whole changes the right rows of a partitioned
  table, and of one that other tables inherit from. DuckDB identifies a row by its `ctid` only, and also
  changes the rows of other partitions with the same one.
- `CREATE OR REPLACE TABLE t AS` with a query that reads `t` works.
- Names that are words of Postgres' own grammar only are quoted.

**Catalog and pool**

- Passwords, tokens and other secrets of the string that `ATTACH` gets are shown as `redacted`: in the path
  of `duckdb_databases()` and `PRAGMA database_list`, and in the error of a failed connection. If it is
  not clear what a password is in it, because of a mistake or a `/` that is not encoded, nothing of it is
  shown. DuckDB shows passwords as they are. In its prompt, a part of a password that looks like `host=` can appear.
- A failed `ATTACH` makes one attempt to connect. DuckDB makes two, which is for a problem of OpenSSL
  that Rustls does not have.
- After a rolled-back `CREATE` or `DROP`, the catalog is read again.
- With `pg_staleness_query_enabled`, a table is also found to be changed if only its last column did.
- The settings of the pool count for the database, not for the session that read them last.
- `postgres_pin_connection` and `postgres_close_pinned_connection` do their work for each row of
  their input. DuckDB does it for the first one.
- `postgres_query` keeps characters at the end of its text that are not ASCII.

## AWS

Where roastedDuck differs from the aws extension that DuckDB publishes for 2.0.1 (`9ba41b09a0`). The
first group was seen with both engines, against a local server in place of AWS.

- `TYPE redshift` and `TYPE athena` say that the extension of that name from `aws.amazon.com` has to
  be installed, but it cannot be loaded here: it is built for DuckDB's C++ classes. `TYPE
  redshift_postgres` works for clusters, workgroups and namespaces of Redshift.
- An ARN of S3 Tables needs the `iceberg` extension, which roastedDuck does not have.
- With `enable_external_access = false`, no function of the extension calls AWS. DuckDB only checks
  the setting in the `s3_*` functions for buckets, and in `ATTACH`.
- A prepared call of a function that changes something does so each time it runs. In DuckDB the second
  `EXECUTE` returns no rows and does nothing.
- An `ATTACH` for a name that is taken fails before anything is asked of AWS. DuckDB finds out last.
- An error of `TYPE redshift_postgres` never shows the password. DuckDB leaves it in when it has a quote
  or a backslash and the server could not be reached.
- The tag `created-by-version` has the version of roastedDuck. DuckDB's has the commit of its extension.
- Names of buckets are escaped in requests: `a/b` is one bucket, whose name AWS then refuses. DuckDB asks
  for the object `b` of the bucket `a`. A name with a dot also works with an endpoint that is an IP
  address.
- `journal_expiration_days` above 2,147,483,647 and a `max_duration` that is too long for a date are
  errors. In DuckDB the numbers wrap around.
- `__aws__s3tables__bucket__create(NULL)` makes a bucket with a name of its own, and a stack without a
  status is an error of the statement. Both raise an internal error in DuckDB, and the second one
  makes the database unusable.

These follow from the source of the extension:

- `duckdb_secrets()` does not look for the default credentials: the secrets of the storage
  `aws_default` stay `lazy` until something needs them.
- STS is reached at `AWS_ENDPOINT_URL` and `AWS_ENDPOINT_URL_STS` as well.
- Credentials of `aws login` cannot be the ones that a role is assumed with.
- Directory buckets, access points and Outposts are refused where a bucket is expected.
- When a function fails or is interrupted halfway, it removes what it made. DuckDB does not after an
  interrupt.

## Rows that `ORDER BY ... LIMIT` loses in DuckDB

For `ORDER BY column LIMIT n`, both engines read the row groups in the order of their minimum or
maximum and stop when enough rows are sure to come first. With `OFFSET`, they skip row groups whose
rows all come before it. DuckDB 2.0.1 gets both wrong in some cases, and returns wrong rows without an
error. DuckDB 1.5.6 also gives the wrong row in the first case. roastedDuck returns the right rows
(`crates/roastedduck/tests/order_by_limit.rs`). The cases:

- After a `DELETE` or `UPDATE`, DuckDB still counts the old minimum or maximum of a row group as a row:

  ```sql
  ATTACH 'x.db' AS d (ROW_GROUP_SIZE 2048); USE d;
  CREATE TABLE t(id BIGINT);
  INSERT INTO t SELECT i FROM range(0, 2048) r(i);
  INSERT INTO t SELECT i FROM range(1500, 3548) r(i);
  INSERT INTO t SELECT i FROM range(3000, 5048) r(i);
  DELETE FROM t WHERE id > 3100 AND rowid >= 4096;
  SELECT id FROM t ORDER BY id DESC LIMIT 1;  -- 3547; DuckDB: 3100
  ```

  The small row groups only keep the example short. The same happens at the default size.
- Row groups that start with the same value can be counted twice.
- `OFFSET` skips a number of row groups. If another connection appends row groups between planning
  and the scan, it skips the wrong ones.

## Rows that filters on VARIANT fields lose in DuckDB

At a checkpoint DuckDB 2.0.1 shreds the VARIANTs of row groups with at least 30,000 rows
(`variant_minimum_shredding_size`) and leaves those of smaller ones as they are, usually the
last of a table. The statistics of an unshredded row group say neither, and merging them into
those of the table ignores them. A filter above the largest value of the shredded row groups
then returns nothing:

```sql
ATTACH 'x.db' AS x; USE x;
CREATE TABLE t AS SELECT {'a': i}::VARIANT AS v FROM range(1000000) r(i);
CHECKPOINT x;
SELECT count(*) FROM t WHERE v.a::BIGINT > 990000;   -- DuckDB: 0, roastedDuck: 9999
```

`count(v.a)` counts the rows of such a row group even if they have no field `a`.

roastedDuck records that such a row group is not shredded, which DuckDB reads and merges
correctly. It does not use the statistics of a table from a file if values are stored
unshredded, because DuckDB may have written them.

## SEMI joins with a condition on one side

A SEMI join whose condition refers to its right side only becomes a cross product with `LIMIT 1` of
that side. The join order optimizer of DuckDB 2.0.1 can take relations and filters out from under the
`LIMIT`. If the right side is a join itself, the `LIMIT` is lost, and a row appears once for every
match. If it is not, the condition is evaluated after the `LIMIT`, for one row that may not be the one
that fulfills it. roastedDuck keeps an operator that limits or removes rows, and what is below it, as
one relation (`crates/roastedduck/tests/joins.rs`):

```sql
CREATE TABLE a AS SELECT i AS id FROM range(3) r(i);
CREATE TABLE b AS SELECT i AS id FROM range(4) r(i);
CREATE TABLE d AS SELECT i AS id FROM range(5) r(i);
SELECT count(*) FROM (SELECT id, count(*) c FROM a GROUP BY id) y
SEMI JOIN (b CROSS JOIN d) ON b.id > 1 WHERE y.id <= y.c;  -- 2; DuckDB: 20

CREATE TABLE h AS SELECT unnest([1, 2, 3, 4, 5, 6, 7, 8, 9, 9]) AS id;
SELECT count(x.id) FROM a LEFT JOIN (a x SEMI JOIN (SELECT id, count(*) c FROM h GROUP BY id) y
ON y.id = y.c + 7) ON a.id = x.id WHERE x.id < 2 OR a.id = a.id;  -- 3; DuckDB: 0
```

## Plans that differ from those of DuckDB 2.0.1

The join order optimizer has the join orders and estimates of DuckDB 2.0.1 in all queries of TPC-H, JOB
and TPC-DS except query 44. Of 800 random queries, 33 had another order or estimate. These differences
are known (`crates/roastedduck/tests/joins.rs`, [design](../docs/v2.0-join-order.md)):

- An `INSERT`, `UPDATE`, `DELETE` or `MERGE` in a CTE, and the transition table of a trigger, are
  estimated at the rows they write. DuckDB takes none and builds a hash table on them.
- If both inputs of a join are estimated empty, or one is a join whose inputs are not, these count as one
  row when the side to build is chosen. DuckDB takes them for smaller than anything else.
- Operators on empty inputs are removed in more cases.
- A SEMI or ANTI join without an equality that has a comparison and another condition, such as
  `x.i < y.i AND (x.k = 1 OR y.k = 2)`, is a blockwise nested loop join; DuckDB's is a nested loop join.
- A condition that follows from two others, such as `(x.a + x.a) % 3 <> 1` from `x.a = y.a` and
  `(x.a + y.a) % 3 <> 1`, can stay in a filter above the scan if the scan has another filter. It then
  lowers the estimate once more.
- A projection above a `LATERAL` join is moved above it even if the join leaves out columns that the
  projection reads. DuckDB fails with `INTERNAL Error: Failed to bind column reference`.
- DuckDB computes a common aggregate without groups once (TPC-DS query 44); roastedDuck does not.

## Shell

- `.last` shows the last result, or its full plan if that query was profiled. DuckDB keeps showing the
  profile of an earlier query after others that were not profiled.
- `PRAGMA database_size` and `duckdb_memory()` count the 256 KiB that their own result takes. DuckDB reads
  the numbers just before it reserves them.

## Unicode version of regular expressions

`\p{L}`, `\p{Han}` and the other Unicode classes follow a newer version of Unicode than DuckDB's RE2.
They also match characters that RE2 does not know yet, such as 4,865 newer letters in `\p{Lo}`.

## Statement verification and debug settings of DuckDB 2.0.1

DuckDB 2.0.1 replaced 1.5.6's query verification with debug settings
([v2.0-m6-settings-explain.md](../docs/v2.0-m6-settings-explain.md)). roastedDuck has them, except:

- `debug_verify_statement = 'serialize_statement'` serializes `SELECT` only. `INSERT`, `UPDATE` and
  `DELETE` fail with `Not implemented`.
- The `VERIFY_*` modes of `debug_verification_mode` fail with `Not implemented`.
- `PRAGMA verify_parallelism` does not split CSV, Parquet and JSON files further. DuckDB does not
  either.

They only check queries, and do not change the result of a correct one.

## Python client

The client is duckdb-python 2.0.1 with another native module
([python-bindings.md](../docs/python-bindings.md)). Every difference that is left:

**Results that differ on purpose**

- Seven tests of upstream's suite expect a defect of DuckDB (`xfail(strict=True)`) that roastedDuck does not
  have, so they count as failures: `STRUCT` columns with dictionaries (four), timestamps in seconds and
  milliseconds outside the range of microseconds (two), and the modification time that `read_text` gives for a
  remote file whose protocol has none (one).
- `TRY_CAST` of such a timestamp to `VARCHAR` gives `NULL`. DuckDB raises an error.
- A table function whose name holds a lone surrogate raises `InvalidInputException`. DuckDB raises
  `RuntimeError: std::bad_cast`. Parameters in a `Mapping` that is no `dict` raise a `TypeError` where DuckDB
  raises that same error.
- JSON that is not UTF-8 is quoted in an error with replacement characters where DuckDB copies the bytes.

**Texts**

- An error of a cast inside `executemany` does not show the line of the statement (`LINE 1: ... ^`).
- Internal errors have no C++ stack trace.
- `peak_buffer_memory` of a profile is 0 for queries that reserve nothing from the buffer manager; DuckDB
  reports 32 to 64 KiB.

**What comes from nanobind**

Upstream builds its module with nanobind, this one with PyO3 and CPython's own types.

- Functions are `builtin_function_or_method` and `method_descriptor` objects without nanobind's
  `__nb_signature__`, and classes have the metaclass `type`. Their names, modules, docstrings and `repr`
  are upstream's.
- The enumerations have no `__nb_enum__`. `DuckDBPyType` has all six comparison slots, and its `__eq__`
  and `__new__` have CPython's slot docstrings.
- `df` has one signature where nanobind lists the same one twice.
- The text of a `TypeError` for a wrong `self` is CPython's.
- `_set_leak_report` does nothing, because PyO3 has no report of leaked instances. Four upstream tests read
  that report or a nanobind signature and fail.
- `_duckdb.__rust_engine__` is `True`.

**Speed only**

- A prepared statement is planned again for each set of values. DuckDB keeps the plan. It shows in
  `executemany` of single rows whose values have the types of the columns.
- Strings of `object` columns are copied out of Python; DuckDB points into Python's memory, which it then
  has to keep alive.
