#!/usr/bin/env python3
"""Package the Apple libraries of build_apple_slices.py as a Swift SDK and test it on this Mac and in a simulator.

Every stage writes into its own directory under --out and is skipped when its receipt exists. A stage that failed
must be moved away before it runs again. The result is what package_apple_release.py needs: the SDK, the build
for devices, and evidence.json with the receipts. Nothing runs on a physical device.
"""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

from verify_apple_release import CERTIFICATE, sha

ROOT = Path(__file__).resolve().parents[2]
SWIFT = ROOT / "scripts/swift-tests"
sys.path.insert(0, str(SWIFT))
from package_identity import symlinks, verify_manifest, verify_sdk  # noqa: E402

FRAMEWORKS = {"macos": "macos-arm64", "simulator": "ios-arm64-simulator"}
CASES = 133


def read(path):
    return json.loads(path.read_text())


def write(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


def run(command, log=None, **options):
    command = [str(part) for part in command]
    if log is None:
        return subprocess.run(command, check=True, **options)
    with log.open("x") as output:
        return subprocess.run(command, stdout=output, stderr=subprocess.STDOUT, check=True, **options)


def python(script, *arguments, log):
    run([sys.executable, SWIFT / script, *arguments], log)


def sdk_path(name):
    return subprocess.check_output(["xcrun", "--sdk", name, "--show-sdk-path"], text=True).strip()


def sign(path):
    run(["codesign", "--force", "--sign", "rustdb-dev", "--timestamp=none", path])
    run(["codesign", "--verify", "--strict", path])


def section_hash(binary):
    """The machine code of a test program, which adding a search path and signing must not change."""
    return subprocess.check_output(["otool", "-X", "-s", "__TEXT", "__text", str(binary)])


class Qualification:
    def __init__(self, args):
        self.args, self.out = args, args.out.resolve()
        (self.out / "tmp").mkdir(parents=True, exist_ok=True)
        self.sdk = self.out / "sdk"
        self.xcframework = self.sdk / "DuckDBRust/Artifacts/Cduckdb.xcframework"
        self.certificate = args.slices / "macos-arm64/rustdb-dev.pem"

    def framework(self, platform):
        return self.xcframework / FRAMEWORKS[platform] / "Cduckdb.framework"

    def image(self, platform):
        return (self.framework(platform) / "Cduckdb").resolve()

    def package(self):
        slices = [part for name in ("macos-arm64", "ios-arm64", "ios-simulator-arm64")
                  for part in ("--slice", f"{name}={self.args.slices / name}")]
        python("package-apple.py", "--source", self.args.source, *slices, "--certificate-sha256", CERTIFICATE,
               "--out", self.sdk, log=self.out / "package.log")
        python("package_identity.py", "--sdk", self.sdk, "--certificate", self.certificate,
               "--certificate-sha256", CERTIFICATE, "--tmpdir", self.out / "tmp", log=self.out / "package-sign.log")

    def consumer(self, name, *arguments):
        python("consumer.py", "--sdk", self.sdk, "--certificate-sha256", CERTIFICATE, "--out", self.out / name,
               *arguments, log=self.out / (name + ".log"))

    def mac_typed(self):
        self.consumer("mac-typed")

    def mac_deployed(self):
        python("deploy.py", "--consumer-run", self.out / "mac-typed", "--out", self.out / "mac-deployed",
               log=self.out / "mac-deployed.log")

    def mac_encryption(self):
        self.consumer("mac-encryption", "--consumer-source", SWIFT / "EncryptionProbe.swift")

    def device(self):
        self.consumer("device", "--triple", "arm64-apple-ios15.0", "--apple-sdk", sdk_path("iphoneos"), "--build-only")

    def simulator_consumer(self):
        self.consumer("simulator-consumer", "--consumer-source", SWIFT / "EncryptionProbe.swift", "--triple",
                      "arm64-apple-ios15.0-simulator", "--apple-sdk", sdk_path("iphonesimulator"), "--build-only")

    def suite_package(self):
        python("prepare-ios-suite.py", "--source", self.args.source, "--sdk", self.sdk, "--certificate-sha256",
               CERTIFICATE, "--tmpdir", self.out / "tmp", "--out", self.out / "suite", log=self.out / "suite.log")

    def build_suite(self, out, *arguments):
        """Build the test bundle and put the signed framework of the SDK into it."""
        out.mkdir()
        directories = {name: out / name for name in ["build", "cache", "config", "security", "tmp", "module-cache"]}
        for directory in directories.values():
            directory.mkdir()
        environment = dict(os.environ, TMPDIR=str(directories["tmp"]), TZ="UTC",
                           CLANG_MODULE_CACHE_PATH=str(directories["module-cache"]),
                           SWIFTPM_MODULECACHE_OVERRIDE=str(directories["module-cache"]))
        run(["nice", "-n", "10", "swift", "build", "--build-tests", "--jobs", "1", "--package-path",
             self.out / "suite/Suite", "--scratch-path", directories["build"], "--cache-path", directories["cache"],
             "--config-path", directories["config"], "--security-path", directories["security"], *arguments],
            out / "build.log", env=environment)
        bundles = [path for path in directories["build"].rglob("*.xctest") if path.is_dir()]
        assert len({path.resolve() for path in bundles}) == 1, bundles
        bundle = out / bundles[0].name
        shutil.copytree(bundles[0].resolve(), bundle, symlinks=True)
        return bundle

    def finish_bundle(self, bundle, platform):
        """Returns the test program and whether its code is what the compiler wrote."""
        root = bundle / "Contents" if platform == "macos" else bundle
        program = (root / "MacOS" if platform == "macos" else root) / bundle.stem
        code = section_hash(program)
        frameworks = root / "Frameworks"
        shutil.rmtree(frameworks / "Cduckdb.framework", ignore_errors=True)
        frameworks.mkdir(exist_ok=True)
        shutil.copytree(self.framework(platform), frameworks / "Cduckdb.framework", symlinks=True)
        search_path = "@loader_path/../Frameworks" if platform == "macos" else "@loader_path/Frameworks"
        commands = subprocess.check_output(["otool", "-l", str(program)], text=True)
        for path in re.findall(r"cmd LC_RPATH\n.*\n\s+path (.+) \(offset", commands):
            run(["install_name_tool", "-delete_rpath", path, program], capture_output=True)
        run(["install_name_tool", "-add_rpath", search_path, program], capture_output=True)
        sign(program)
        sign(bundle)
        return program, code == section_hash(program), (frameworks / "Cduckdb.framework/Cduckdb").resolve()

    def verdicts(self, out, returncode, expected, identity_file, platform):
        text = (out / "run.log").read_text()
        names = {state: re.findall(r"Test Case '-\[(\S+ \S+)\]' " + state, text) for state in ("started", "passed", "failed")}
        identity = read(identity_file)
        assert returncode == 0 and not names["failed"], (returncode, names["failed"])
        assert len(names["started"]) == len(set(names["started"])) == len(names["passed"]) == CASES
        assert set(names["started"]) == set(names["passed"])
        assert identity["function_image"] == str(expected) and identity["engine_images"] == [str(expected)]
        assert identity["version"] == "v" + read(ROOT / "release.json")["compatibility_version"]
        assert sha(expected) == sha(self.image(platform)), "The tests used another library"
        return sorted(names["passed"]), identity

    def mac_suite(self):
        out = self.out / "mac-suite"
        program, unchanged, library = self.finish_bundle(self.build_suite(out, "--triple", "arm64-apple-macosx12.0"), "macos")
        # The tests that create a database file ask for a temporary directory next to the caches.
        (out / "home/Library/Caches").mkdir(parents=True)
        environment = dict(os.environ, TMPDIR=str(out / "tmp"), CFFIXED_USER_HOME=str(out / "home"), TZ="UTC",
                           ROASTEDDUCK_SWIFT_EXPECTED_LIBRARY=str(library),
                           ROASTEDDUCK_SWIFT_IDENTITY_REPORT=str(out / "identity.json"))
        with (out / "run.log").open("x") as log:
            bundle = program.parents[2]
            result = subprocess.run(["nice", "-n", "10", "xcrun", "xctest", str(bundle)], env=environment,
                                    stdout=log, stderr=subprocess.STDOUT, timeout=600)
        names, identity = self.verdicts(out, result.returncode, library, out / "identity.json", "macos")
        assert unchanged
        write(out / "summary.json", {"passed": True, "cases": len(names), "case_ids": names,
                                     "native_sha256": sha(library), "runtime_identity": identity})

    def simulator_suite(self):
        out = self.out / "simulator-suite"
        platform = Path(sdk_path("iphonesimulator")).parents[2]
        program, unchanged, library = self.finish_bundle(self.build_suite(
            out, "--triple", "arm64-apple-ios15.0-simulator", "--sdk", sdk_path("iphonesimulator"),
            "-Xswiftc", "-F" + str(platform / "Developer/Library/Frameworks"),
            "-Xswiftc", "-I" + str(platform / "Developer/usr/lib"),
            "-Xlinker", "-F" + str(platform / "Developer/Library/Frameworks"),
            "-Xlinker", "-L" + str(platform / "Developer/usr/lib")), "simulator")
        before = sha(program)
        environment = dict(os.environ, SIMCTL_CHILD_TZ="UTC", SIMCTL_CHILD_ROASTEDDUCK_SWIFT_EXPECTED_LIBRARY=str(library),
                           SIMCTL_CHILD_ROASTEDDUCK_SWIFT_IDENTITY_REPORT=str(out / "identity.json"))
        with (out / "run.log").open("x") as log:
            result = subprocess.run(["xcrun", "simctl", "spawn", self.args.device,
                                     str(platform / "Developer/Library/Xcode/Agents/xctest"), str(program.parent)],
                                    env=environment, stdout=log, stderr=subprocess.STDOUT, timeout=900)
        names, identity = self.verdicts(out, result.returncode, library, out / "identity.json", "simulator")
        assert unchanged and sha(program) == before
        write(out / "summary.json", {
            "exit_code": result.returncode, "started": len(names), "passed": len(names), "failed": [], "case_ids": names,
            "same_case_ids": names == read(self.out / "mac-suite/summary.json")["case_ids"],
            "runtime_identity_verified": True, "runtime_identity": identity, "test_sections_unchanged": unchanged,
            "new_framework_sha256": sha(library), "physical_device_verified": False, "device_udid": self.args.device,
            "source_commit": read(self.args.slices / "ios-simulator-arm64/provenance.json")["source_commit"]})

    def simulator_encryption(self):
        out = self.out / "simulator-encryption"
        built = Path(read(self.out / "simulator-consumer/summary.json")["executable"])
        (out / "data").mkdir(parents=True)
        program = out / "Consumer"
        shutil.copy2(built, program)
        shutil.copytree(self.framework("simulator"), out / "Cduckdb.framework", symlinks=True)
        run(["install_name_tool", "-add_rpath", "@executable_path/.", program], capture_output=True)
        sign(program)
        run(["xcrun", "simctl", "spawn", self.args.device, program, out / "data"], out / "run.log", timeout=300)
        report, library = read(out / "data/consumer.json"), out / "Cduckdb.framework/Cduckdb"
        assert report["engine_images"] == [str(library)] == [report["function_image"]]
        assert sha(library) == sha(self.image("simulator"))
        headers = []
        for check in report["checks"]:
            cipher, version = check.split("-")[:2]
            file = out / f"data/{cipher}-{version}.duckdb"
            header = file.read_bytes()[:120]
            # The metadata of the encryption ends with the cipher and the version.
            assert header[8:12] == b"DUCK" and header[-2:] == bytes([{"GCM": 1, "CTR": 2}[cipher], int(version[1])]), check
            headers.append({"file": file.name, "sha256": sha(file), "header_hex": header.hex()})
        write(out / "summary.json", {
            "passed": True, "native_sha256": sha(library), "checks": report["checks"], "format_headers_verified": len(headers),
            "headers": headers, "runtime_identity": report, "physical_device_verified": False})

    def cpp_consumer(self):
        """The same Swift program with DuckDB's own library, laid out like the one of mac-deployed."""
        out = self.out / "cpp"
        distribution = out / "distribution"
        (distribution / "lib").mkdir(parents=True)
        library = distribution / "lib/libduckdb.dylib"
        shutil.copy2(self.args.cpp_library, library)
        run(["install_name_tool", "-id", "@rpath/libduckdb.dylib", library], capture_output=True)
        sign(library)
        python("prepare.py", "--source", self.args.source, "--library", library, "--engine", "cpp",
               "--out", out / "DuckDB", log=out / "prepare.log")
        client = out / "client"
        (client / "Sources/Consumer").mkdir(parents=True)
        shutil.copy2(SWIFT / "Consumer.swift", client / "Sources/Consumer/main.swift")
        (client / "Package.swift").write_text('''// swift-tools-version: 5.7
import PackageDescription
let package = Package(
    name: "Consumer",
    platforms: [.macOS(.v11)],
    dependencies: [.package(path: "../DuckDB")],
    targets: [.executableTarget(name: "Consumer", dependencies: [.product(name: "DuckDB", package: "DuckDB")])]
)
''')
        for name in ["build", "cache", "config", "security", "tmp"]:
            (out / name).mkdir()
        command = ["swift", "build", "--jobs", "1", "--package-path", client, "--scratch-path", out / "build", "--cache-path",
                   out / "cache", "--config-path", out / "config", "--security-path", out / "security"]
        environment = dict(os.environ, TMPDIR=str(out / "tmp"))
        run(command, out / "build.log", env=environment)
        location = subprocess.check_output([str(part) for part in command] + ["--show-bin-path"], env=environment, text=True)
        program = distribution / "Consumer"
        shutil.copy2(Path(location.strip()) / "Consumer", program)
        commands = subprocess.check_output(["otool", "-l", str(program)], text=True)
        for path in re.findall(r"cmd LC_RPATH\n.*\n\s+path (.+) \(offset", commands):
            run(["install_name_tool", "-delete_rpath", path, program], capture_output=True)
        run(["install_name_tool", "-add_rpath", "@executable_path/lib", program], capture_output=True)
        sign(program)
        shutil.copy2(self.certificate, distribution / "rustdb-dev.pem")
        manifest = distribution / "SHA256SUMS"
        manifest.write_text("".join(f"{sha(path)}  {path.relative_to(distribution)}\n"
                                    for path in [program, library, distribution / "rustdb-dev.pem"]))
        run(["codesign", "--force", "--sign", "rustdb-dev", "--timestamp=none", "--identifier",
             "dev.rustdb.SwiftConsumerDistributionManifest", "--detached", distribution / "SHA256SUMS.csig", manifest])
        verify_manifest(distribution, CERTIFICATE, self.out / "tmp")
        write(out / "summary.json", {"library_sha256": sha(self.args.cpp_library), "signed_library_sha256": sha(library)})

    def mac_interop(self):
        python("interop-apple.py", "--cpp", self.out / "cpp/distribution", "--rust", self.out / "mac-deployed/distribution",
               "--certificate-sha256", CERTIFICATE, "--out", self.out / "mac-interop", log=self.out / "mac-interop.log")

    def evidence(self):
        files = {"device-build.json": "device/summary.json", "device-build.log": "device/build.log",
                 "device-command.json": "device/manifest.json", "mac-deployed.json": "mac-deployed/summary.json",
                 "mac-encryption.json": "mac-encryption/summary.json", "mac-interop.json": "mac-interop/verification.json",
                 "mac-suite.json": "mac-suite/summary.json", "mac-suite.log": "mac-suite/run.log",
                 "simulator-encryption.json": "simulator-encryption/summary.json",
                 "simulator-suite.json": "simulator-suite/summary.json", "simulator-suite.log": "simulator-suite/run.log"}
        paths = {name: str(self.out / file) for name, file in files.items()}
        for name in ("macos-arm64", "ios-simulator-arm64", "ios-arm64"):
            paths[name + "-build-provenance.json"] = str(self.args.slices / name / "provenance.json")
            paths[name + "-build.jsonl"] = str(self.args.slices / name / "build.jsonl")
        assert all(Path(path).is_file() for path in paths.values())
        assert symlinks(self.sdk / "DuckDBRust") == read(self.sdk / "sdk-symlinks.json")
        verify_sdk(self.sdk, CERTIFICATE, self.out / "tmp")
        write(self.out / "evidence.json", paths)

    def stages(self):
        return [(self.package, "sdk/SHA256SUMS.csig"), (self.mac_typed, "mac-typed/summary.json"),
                (self.mac_deployed, "mac-deployed/summary.json"), (self.mac_encryption, "mac-encryption/summary.json"),
                (self.device, "device/summary.json"), (self.suite_package, "suite/preparation.json"),
                (self.mac_suite, "mac-suite/summary.json"), (self.simulator_consumer, "simulator-consumer/summary.json"),
                (self.simulator_encryption, "simulator-encryption/summary.json"),
                (self.simulator_suite, "simulator-suite/summary.json"), (self.cpp_consumer, "cpp/summary.json"),
                (self.mac_interop, "mac-interop/verification.json"), (self.evidence, "evidence.json")]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--slices", type=Path, required=True, help="the output of build_apple_slices.py")
    parser.add_argument("--source", type=Path, required=True, help="DuckDB's source tree")
    parser.add_argument("--cpp-library", type=Path, required=True, help="DuckDB's own libduckdb.dylib")
    parser.add_argument("--device", required=True, help="the UDID of a booted iOS simulator made for these tests")
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    args.slices, args.source = args.slices.resolve(), args.source.resolve()
    qualification = Qualification(args)
    for stage, receipt in qualification.stages():
        done = (qualification.out / receipt).exists()
        if not done:
            stage()
            assert (qualification.out / receipt).exists(), stage.__name__
        print(stage.__name__, "done before" if done else "passed", flush=True)


if __name__ == "__main__":
    main()
