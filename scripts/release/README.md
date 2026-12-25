# Release pipeline

`release.json` names the version, the branch and the DuckDB release it follows. `render_homebrew.py` renders a base
formula from accepted SDK checksums; the tap workflow packages, tests and pours
real Homebrew bottles, then public-download checks verify them. Never substitute
an SDK tarball for a Homebrew bottle or invent artifact checksums.

## Build and qualify

`.github/workflows/build-candidate.yml` builds from a recorded Git commit and
locked dependency graph. It scans dependencies, builds native SDKs and two
Python wheels per platform (`wheel_matrix.py`: one for CPython 3.11, one of the stable ABI for
3.12 and later), executes security/persistence harnesses on native
targets, compares the pinned Python fast suite with the official C++ control (every verdict must be
the same, except those that `python/test-differences.json` declares with a reason),
and rebuilds an extracted source archive outside the checkout. Each native target
also runs the full public C API (199 cases), isolated ADBC (105 cases), Go (1,007
cases), and Swift (132 upstream cases plus one image-identity case) suites.
The ADBC test bridge is isolated from the 549-export shipping library. A separate
public ADBC 1.0/1.1 consumer uses the shipped header and feature-free library and
checks Arrow schema/batch ownership after releasing the result stream.

`inspect_distribution.py` validates the actual metadata, README, URLs, platform/ABI
tags, native architecture, wheel RECORD, and source closure prerequisites.
`complete_wheels.py` adds third-party notices without changing native entries.
`verify_native_inputs.py` verifies the producer's source identity and complete
native file set before execution. `verify_qualification.py` reconciles every
platform and ABI with producer manifests, installation hashes, in-process image
identities, paired test outcomes, and all four encrypted-storage profiles.
The publisher repeats this reconciliation using the source workflow's raw
artifacts; acceptance booleans alone cannot authorize publication.

## Freeze and promote

The Apple package is made on a Mac with the signing identity, from the candidate's commit:

1. `build_apple_slices.py` builds and signs the library for macOS, the iOS simulator and iOS.
2. `qualify_apple.py` packages them as a Swift SDK, and runs the 133 cases, the encryption checks and the
   exchange of files with DuckDB on macOS and in a booted simulator.
3. `package_apple_release.py` packs the SDK with its receipts. Extract the archive and run
   `scripts/swift-tests/consumer.py` on it.
4. `assemble_release.py` downloads the candidate run's artifacts, verifies them and the Apple archive, and
   writes the files of the GitHub release with `launch-acceptance.json` and `SHA256SUMS`. It publishes nothing.

Preserve raw failures and explicit platform exceptions. `launch-acceptance.json` lists the jobs that failed in
earlier attempts of the run.

Publish a GitHub release containing the exact tested distributions, checksums,
producer manifest and an evidence-backed `launch-acceptance.json`. That manifest
must name the successful source/qualification runs and the actual final native
image hashes for each gate. It must not be synthesized from build success alone.

`.github/workflows/pypi-publish.yml` verifies that acceptance record, producer
workflow identity and distribution hashes, then publishes the same wheels and
source archive using the PyPI trusted publisher for `amirbaron/roastedDuck`,
workflow `pypi-publish.yml`, environment `pypi`. No long-lived token is needed.
The workflow checks ordinary PyPI resolution and installed native hashes on all
15 cells (five Pythons on three platforms). Live install documentation changes only after those pass.

`archive_native_sdk.py` checks complete shipping inventories, including the CLI,
static libraries, headers and notices. `package_apple_release.py` preserves the
qualified Apple framework bytes, signs their evidence and notices, and records
engine-source equivalence separately from build-checkout timing. The publisher
checks the Apple archive's pinned signature, three ARM slices, full Mac and
simulator runtime receipts, and device build-only identity. It never upgrades
the physical-device exception into a runtime pass.

Native SDKs retain the complete pinned Go client source. Linux Swift packages
are archived, extracted, built into a separate consumer, and relocated before
their exact archive and native hashes are accepted. Their source-build artifacts
and public downloads must agree byte for byte.

An already-uploaded PyPI filename must have the exact accepted digest. Never
replace or silently relabel a previously published native build. Use a post
release revision when a security or packaging fix keeps the compatibility target.

## Verification-only observer

Python 3.10's bundled pip 23 reports its SHA-256 using the legacy `hash` field;
newer pip versions also provide `hashes`. Both forms must identify the same
accepted bytes. Conflicting, absent or non-SHA-256 values are rejected.

When only the aggregate receipt interpreter needs correction, keep the native
producer and release tag frozen. `observe-candidate.yml` uses a separately
identified verification-tools commit and the immutable producer artifact IDs
and ZIP digests pinned through `observer-inputs.json` and GitHub's API. It
requires every original build, security, source rebuild and runtime qualification
job to succeed. The only permitted failed aggregate is the specifically diagnosed
legacy pip `KeyError: 'hashes'`; that failure remains recorded as a failure.

The observer tests its parser, re-evaluates all 15 Python cells and complete native,
crypto, client, archive and signed Apple evidence, and reconstructs a manifest
from untouched distributions. It never rebuilds, re-signs or repacks wheels.
Product/build-input changes require a new producer. The publisher independently
checks both runs, their commits, job IDs, original artifact IDs/digests, raw
receipts and promoted archive bytes. A successful observer does not turn a failed
original workflow into a green one.

Apple input assets are staged in a private draft release solely for transport to
the observer. This creates no official release/tag or publication claim. Public
promotion follows complete observer acceptance; PyPI and live-install checks
remain separate requirements.

### Recovery of unstarted hosted jobs

The frozen producer encountered a GitHub internal server error (correlation ID
`6dd9873b-739a-4cb7-a9a7-5fde0aa6d89a`). All six emitted build/security/source/ARM64
qualification jobs passed; Linux x86_64 and macOS qualification jobs were never
created, and assembly was skipped. GitHub rejected a failed-job retry.

`recover-qualification.yml` runs those two missing jobs against the exact original
artifact IDs and ZIP digests in `recovery-inputs.json`. It checks out the frozen
producer commit and runs its original runtime steps verbatim. The separately
checked-out verification helper only authenticates and downloads the original
inputs. It does not build new engine libraries or Python wheels.

This is a distinct, narrowly bounded observer mode: exactly six original jobs
must remain successful, assembly must remain skipped, and exactly the two missing
jobs must succeed in the pinned recovery run. Any failed original runtime or
build job is rejected. Original and recovery artifacts have separate provenance.
The Linux x86_64 Swift archive is first created by the recovery's unchanged
producer packaging script from the original library, and is explicitly recorded
as a derived recovery artifact. All platform/ABI, image identity, archive,
encryption, and client-suite checks remain mandatory. The original workflow
continues to be reported as failed; recovery does not rewrite its result.

## Maintaining validation dependencies

The wheels of 1.5.6 supported CPython 3.10 to 3.14 with one wheel each; validate them with the
scripts of their tag. This checkout's scripts validate 2.0 and later, so the workflow's
`RELEASE_TAG` moves with the first 2.0 release.

`validate-published-python.yml` requalifies the immutable 1.5.6.post1 wheels when
validation dependencies change. It verifies release checksums and native hashes,
binds the artifact source to its immutable release tag, and runs all five Pythons on each of the
three supported platforms against the same pinned upstream corpus. It does not
rebuild or repack release files. The corpus fetcher and runtime identity guard
must match the release source. The recorded tooling commit may contain newer
engine or CLI work, but these jobs execute only the installed published images;
they do not qualify those unpublished source changes.

Each C++ environment is resolved first; its exact versions constrain the Rust
environment. Both full `pip inspect` inventories and `pip freeze` records are
retained, and the non-engine package/version maps must match. OSV audits all 30
resolved inventories plus the immutable release tag’s Cargo.lock. `--no-resolve` prevents the scanner from
substituting hypothetical transitive versions for those actually installed; no
installed package is omitted from the audit lockfiles. The build workflow also
checks direct validation pins in addition to its Rust lockfile scan.

The original 1.5.6.post1 Cargo scan covered Rust dependencies. The immutable source
archive retains the validation requirements present at release time, including
the older pytest, PyArrow, and fsspec pins. These are not installed by the
roastedduck distribution. Developers rerunning validation should use the current
repository's corrected requirements and workflow; historical receipts and source
archives are not rewritten.

## Historical preview assembler

`package_preview.py` exists only to reproduce the old source2551 1.5.6 preview
from its frozen input bundle. It refuses new security-revision versions and
changed runtime sources. It is not the PyPI builder. Historical artifacts and
failed receipts remain available with their original scope.
