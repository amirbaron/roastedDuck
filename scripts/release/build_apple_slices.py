#!/usr/bin/env python3
"""Build and sign the C library for macOS, the iOS simulator and iOS, as inputs of package-apple.py.

The builds run one after the other with one compiler job: each needs about 10 GB of memory.
"""
import argparse
import datetime
import json
import os
from pathlib import Path
import shutil
import subprocess

from verify_apple_release import CERTIFICATE, engine_inputs, sha, verify_signature

ROOT = Path(__file__).resolve().parents[2]
SLICES = {
    "macos-arm64": ("aarch64-apple-darwin", "macosx", {"MACOSX_DEPLOYMENT_TARGET": "11.0"}),
    "ios-simulator-arm64": ("aarch64-apple-ios-sim", "iphonesimulator", {"IPHONEOS_DEPLOYMENT_TARGET": "15.0"}),
    "ios-arm64": ("aarch64-apple-ios", "iphoneos", {"IPHONEOS_DEPLOYMENT_TARGET": "15.0"}),
}


def git(*arguments):
    return subprocess.check_output(["git", *arguments], cwd=ROOT, text=True).strip()


def now():
    return datetime.datetime.now(datetime.timezone.utc).isoformat()


def assert_sources_are_committed(commit):
    for name, expected in engine_inputs(commit).items():
        assert sha(ROOT / name) == expected, "Differs from the commit: " + name


def build(name, args, commit):
    target, sdk, deployment = SLICES[name]
    out = args.out / name
    (out / "lib").mkdir(parents=True)
    overrides = {
        "CARGO_TARGET_DIR": str(args.target_dir), "CARGO_INCREMENTAL": "0", "CARGO_BUILD_JOBS": "1",
        "TMPDIR": str(args.out / "tmp"), "SOURCE_DATE_EPOCH": git("show", "-s", "--format=%ct", commit), "TZ": "UTC",
        "SDKROOT": subprocess.check_output(["xcrun", "--sdk", sdk, "--show-sdk-path"], text=True).strip(), **deployment,
    }
    # Only the release profile and the flags of the repository may shape the library.
    environment = {key: value for key, value in os.environ.items()
                   if not key.startswith(("CARGO_", "RUST")) and not key.endswith("_DEPLOYMENT_TARGET")}
    command = ["cargo", "build", "--locked", "--release", "-j", "1", "-p", "roastedduck-capi", "--target", target,
               "--message-format=json-render-diagnostics"]
    started = now()
    with (out / "build.jsonl").open("x") as messages, (out / "build.log").open("x") as log:
        subprocess.run(command, cwd=ROOT, env=environment | overrides, stdout=messages, stderr=log, check=True)
    artifacts = [json.loads(line) for line in (out / "build.jsonl").read_text().splitlines()]
    artifact = next(item for item in artifacts if item.get("reason") == "compiler-artifact"
                    and any(file.endswith("libduckdb.dylib") for file in item["filenames"]))
    built = args.target_dir / target / "release/libduckdb.dylib"
    library = out / "lib/libduckdb.dylib"
    shutil.copy2(built, library)
    subprocess.run(["codesign", "--force", "--sign", args.identity, "--timestamp=none",
                    "--identifier", "dev.rustdb.libduckdb", str(library)], check=True)
    symbols = subprocess.check_output(["nm", "-gjU", str(library)], text=True).splitlines()
    (out / "provenance.json").write_text(json.dumps({
        "source_commit": commit, "source_library_sha256": sha(built), "signed_library_sha256": sha(library),
        "platform": name, "profile": "release", "build_command": command, "environment_overrides": overrides,
        "compiler_profile": artifact["profile"], "cargo_artifact_cached": artifact["fresh"],
        "build_started_at": started, "build_completed_at": now(),
        "c_api_export_count": sum(symbol.startswith("_duckdb_") for symbol in symbols),
    }, indent=2) + "\n")
    shutil.copy2(args.certificate, out / "rustdb-dev.pem")
    files = sorted(path for path in out.rglob("*") if path.is_file())
    manifest = out / "SHA256SUMS"
    manifest.write_text("".join(f"{sha(path)}  {path.relative_to(out)}\n" for path in files))
    subprocess.run(["codesign", "--force", "--sign", args.identity, "--timestamp=none", "--identifier",
                    "dev.rustdb.AppleSliceManifest", "--detached", str(out / "SHA256SUMS.csig"), str(manifest)], check=True)
    verify_signature(manifest, out / "SHA256SUMS.csig", out / "rustdb-dev.pem", "openssl", args.out / "tmp", CERTIFICATE)
    print("Built", name, sha(library), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target-dir", type=Path, required=True)
    parser.add_argument("--certificate", type=Path, required=True)
    parser.add_argument("--identity", default="rustdb-dev")
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    args.out, args.target_dir = args.out.resolve(), args.target_dir.resolve()
    (args.out / "tmp").mkdir(parents=True)
    commit = git("rev-parse", "HEAD")
    for name in SLICES:
        assert_sources_are_committed(commit)
        build(name, args, commit)
        assert_sources_are_committed(commit)


if __name__ == "__main__":
    main()
