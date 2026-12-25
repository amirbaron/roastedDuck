#!/usr/bin/env python3
"""Collect the files of a GitHub release from a successful candidate run and the Apple package made on a Mac.

Verifies every file the way prepare_pypi.py does before it publishes, and writes launch-acceptance.json and
SHA256SUMS. It publishes nothing. Needs the tools `gh` and `git`, and about 5 GB under --out.
"""
import argparse
import json
from pathlib import Path
import shutil
import subprocess
import tarfile

from archive_native_sdk import verify_archive as verify_sdk_archive
from observer_protocol import ROOT, api, download_artifact, sha, validate_producer
from qualify_swift_package import verify_archive as verify_swift_archive
from verify_apple_release import verify as verify_apple
from verify_qualification import verify as verify_qualification
from wheel_matrix import WHEEL_COUNT

REPOSITORY = "amirbaron/roastedDuck"
PLATFORMS = ["linux-amd64", "linux-arm64", "macos-arm64"]
LINUX = PLATFORMS[:2]


def read(path):
    return json.loads(path.read_text())


def write(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


def artifact_names():
    names = ["security-report", "qualified-python-distributions", "qualified-python-manifest"]
    for platform in PLATFORMS:
        names += [prefix + platform for prefix in ("candidate-", "candidate-native-manifest-", "qualification-")]
    for platform in LINUX:
        names += ["candidate-swift-" + platform, "candidate-swift-manifest-" + platform]
    return names


def newest_artifacts(catalog):
    """A job that ran again leaves an artifact per attempt; the newest one belongs to the successful attempt."""
    newest = {}
    for record in catalog:
        if record["name"] not in newest or record["created_at"] > newest[record["name"]]["created_at"]:
            newest[record["name"]] = record
    return newest


def unsuccessful_jobs(run):
    """The jobs of earlier attempts of this run that failed. They are part of the published record."""
    result = []
    for attempt in range(1, run["run_attempt"]):
        jobs = api(f"repos/{REPOSITORY}/actions/runs/{run['id']}/attempts/{attempt}/jobs?per_page=100")["jobs"]
        result += [{"attempt": attempt, "name": job["name"], "conclusion": job["conclusion"], "url": job["html_url"],
                    "failed_steps": [step["name"] for step in job["steps"] if step["conclusion"] == "failure"]}
                   for job in jobs if job["conclusion"] not in ("success", "skipped")]
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--run", type=int, required=True)
    parser.add_argument("--apple", type=Path, required=True, help="the output of package_apple_release.py")
    parser.add_argument("--apple-consumer", type=Path, required=True,
                        help="summary.json of consumer.py run on the extracted Apple archive")
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    incoming, files = args.out / "incoming", args.out / "files"
    (args.out / "tmp").mkdir(parents=True)
    incoming.mkdir()
    files.mkdir()

    run = api(f"repos/{REPOSITORY}/actions/runs/{args.run}")
    jobs = api(f"repos/{REPOSITORY}/actions/runs/{args.run}/jobs?per_page=100")["jobs"]
    commit = run["head_sha"]
    release = json.loads(subprocess.check_output(["git", "show", commit + ":release.json"], cwd=ROOT, text=True))
    version = release["version"]
    evidence = validate_producer(run, jobs, REPOSITORY, commit)
    assert run["conclusion"] == "success"
    write(files / "source-workflow.json", run)
    write(files / "producer-jobs.json", jobs)

    catalog = newest_artifacts(api(f"repos/{REPOSITORY}/actions/runs/{args.run}/artifacts?per_page=100")["artifacts"])
    transport = [download_artifact(REPOSITORY, catalog[name], args.run, commit, incoming / name, args.out / "tmp")
                 for name in artifact_names()]
    write(files / "artifact-transport-verification.json", transport)

    python = incoming / "qualified-python-distributions"
    manifest = read(incoming / "qualified-python-manifest/python-distributions.json")
    assert manifest["version"] == version and len(manifest["distributions"]) == WHEEL_COUNT + 1
    for item in manifest["distributions"]:
        assert sha(python / item["filename"]) == item["sha256"]
        shutil.copy2(python / item["filename"], files)
    for path in (incoming / "qualified-python-manifest").glob("*.json"):
        shutil.copy2(path, files)
    qualified = verify_qualification(incoming, manifest, commit)
    assert qualified == read(files / "qualification-verification.json")

    archives = {}
    for platform in PLATFORMS:
        provenance_file = incoming / ("candidate-native-manifest-" + platform) / "build-provenance.json"
        provenance = read(provenance_file)
        archive = incoming / ("candidate-" + platform) / provenance["sdk_archive"]["filename"]
        assert archive.name == f"roastedduck-{version}-{platform}.tar.gz"
        archives[platform] = verify_sdk_archive(archive, provenance)
        shutil.copy2(archive, files)
        shutil.copy2(provenance_file, files / f"native-{platform}-provenance.json")
    write(files / "native-archive-verification.json", archives)
    shutil.copy2(incoming / "candidate-macos-arm64/receipts/mac-component-verification.json", files)
    for platform in LINUX:
        description = incoming / ("candidate-swift-manifest-" + platform) / "swift-distribution.json"
        swift = read(description)
        assert swift["filename"] == f"roastedduck-{version}-swift-{platform}.tar.gz" and swift["version"] == version
        archive = incoming / ("candidate-swift-" + platform) / swift["filename"]
        verify_swift_archive(archive, swift)
        shutil.copy2(archive, files)
        shutil.copy2(description, files / f"swift-{platform}-distribution.json")

    apple = read(args.apple / "apple-distribution.json")
    archive = args.apple / apple["filename"]
    assert archive.name == f"roastedduck-{version}-swift-apple.tar.gz" and sha(archive) == apple["sha256"]
    extracted = args.out / "tmp/apple"
    extracted.mkdir()
    with tarfile.open(archive) as source:
        source.extractall(extracted, filter="data")
    apple_verified = verify_apple(extracted, commit, args.out / "tmp")
    assert apple_verified["native_images"] == apple["native_images"]
    consumer = read(args.apple_consumer)
    assert consumer["run_exit_code"] == 0
    assert consumer["loaded_framework_sha256"] == apple["native_images"]["macos-arm64"]
    write(files / "apple-archive-verification.json", apple_verified)
    shutil.copy2(archive, files)
    shutil.copy2(args.apple / "apple-distribution.json", files)
    shutil.copy2(args.apple_consumer, files / "apple-final-archive-consumer.json")

    security = read(incoming / "security-report/report.json")
    assert not security["results"], "The lock files have packages with known vulnerabilities"
    write(files / "dependency-scan.json", security)
    with tarfile.open(files / "qualification-evidence.tar.gz", "w:gz") as output:
        for platform in PLATFORMS:
            output.add(incoming / ("qualification-" + platform), arcname="qualification-" + platform)

    natives = sorted(qualified["native_images"].values())
    wheels = sorted(set(qualified["python_images"].values()))
    promoted = sorted({*natives, *wheels, *apple["native_images"].values()})
    tested = "qualification-evidence.tar.gz"
    gates = {
        "source_build": ("source-workflow.json", None),
        "resolved_validation_security": ("resolved-environments.json and resolved-environments.inputs.json", None),
        "sdist_rebuild": ("producer-jobs.json: sdist", None),
        "python_15_cells": (tested, wheels),
        "apple_simulator": (archive.name, [apple["native_images"]["ios-simulator-arm64"]]),
        "final_artifact_integrity": ("SHA256SUMS and authenticated native manifests", promoted),
        **{name: (tested, natives) for name in ("crypto_interoperability", "capi_adbc", "go", "swift")},
    }
    write(files / "launch-acceptance.json", {
        "version": version, "release_commit": commit, "source_build_commit": commit, "source_build_run": args.run,
        "source_build_attempt": evidence["producer_attempt"], "unsuccessful_jobs_of_earlier_attempts": unsuccessful_jobs(run),
        "required_successful_runs": [args.run], "verified_source_commits": [commit], "ready_for_pypi": True,
        "known_dependency_advisories_unresolved": [], "promoted_native_image_sha256": promoted,
        "native_images_by_platform": qualified["native_images"], "python_images_by_wheel": qualified["python_images"],
        "apple_images_by_platform": apple["native_images"],
        "apple_engine_source_commit": apple["engine_source_identity_commit"],
        "gates": {name: {"passed": True, "evidence": file} | ({"native_image_sha256": images} if images else {})
                  for name, (file, images) in gates.items()},
        "physical_ios_execution_verified": False, "apple_notarization_verified": False,
        "pypi_publication_verified": False})
    (files / "SHA256SUMS").write_text("".join(f"{sha(path)}  {path.name}\n" for path in sorted(files.iterdir())))
    print("Assembled", len(list(files.iterdir())), "files of", version, "from", commit)


if __name__ == "__main__":
    main()
