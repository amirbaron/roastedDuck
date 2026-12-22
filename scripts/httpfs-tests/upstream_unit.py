#!/usr/bin/env python3
"""Runs the C++ unit tests of duckdb-httpfs against roastedduck.

The tests drive a mock S3 server and look at every request it gets. They are compiled with
`tools/httpfs-unittest/shim.hpp`, which replaces DuckDB's database, connection and file
classes with ours. Tests of the C++ extension's own classes do not compile that way: such
functions, and the tests that call them, are left out and listed in `excluded.txt`.

    upstream_unit.py --source <duckdb-httpfs> --duckdb <DuckDB with build/release> \
        --library <libhttpfs_unittest.dylib> --openssl <prefix> --out <directory>
"""
import argparse
import os
import pathlib
import re
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from xml.etree import ElementTree

REPOSITORY = pathlib.Path(__file__).resolve().parents[2]
SHIM = REPOSITORY / "tools/httpfs-unittest"
# These load the C++ extension, register the test's secret provider or read its state.
REPLACED = {
    "LoadExtension": "",
    "LoadHTTPFSExtension": "",
    "RegisterRefreshProvider": "",
    "Enabled": """
	auto result = con.Query("SELECT current_setting('s3_enable_deprecated_url_parameters')::BOOLEAN");
	return result->GetValue(0, 0).ToString() == "true";""",
}


def members(lines, start, end):
    """The functions of a type whose definition these lines are."""
    result, opened = [], None
    for number in range(start + 1, end):
        if opened is None and re.match(r"\t[A-Za-z]", lines[number]) and "(" in lines[number]:
            opened = number
        if opened is not None and re.match(r"\t}|\t\S.*;\s*$", lines[number]):
            result.append((opened, number))
            opened = None
    return result


def blocks(lines):
    """The top-level functions, tests and types: (first line, last line), from 0."""
    result, start = [], None
    for number, line in enumerate(lines):
        if start is None:
            if re.match(r"[A-Za-z]", line) and not re.match(r"namespace|using|extern", line):
                start = number
        if start is None:
            continue
        # A line of a string can end with a semicolon, but only after the opening brace.
        declaration = line.rstrip().endswith(";") and not any("{" in text for text in lines[start:number])
        if line.startswith("}") or declaration:
            result.append((start, number))
            start = None
    return result


def name_of(lines):
    text = " ".join(lines)
    test = re.match(r'TEST_CASE\(\s*"((?:[^"\\]|\\.)*)"', text)
    if test:
        return f'TEST_CASE "{test[1]}"'
    head = re.split(r"[({=;]", re.sub(r"^template\s*<[^>]*>\s*", "", text))[0].split()
    return head[-1] if head else text[:60]


def prepared(path):
    """The file without the extension's headers, and without what loads the extension."""
    text = re.sub(
        r'^#include "(?!s3/mock_s3_server|s3/s3_test_helper|http/http_test_helper|duckdb|catch).*$', "",
        path.read_text(), flags=re.M,
    )
    lines = text.split("\n")
    for start, end in reversed(blocks(lines)):
        body = REPLACED.get(name_of(lines[start : end + 1]).split("::")[-1])
        if body is not None and lines[end] == "}":
            opening = next(n for n in range(start, end + 1) if lines[n].rstrip().endswith("{"))
            lines[opening + 1 : end] = [body.replace("\n", " "), *[""] * (end - opening - 2)]
    return lines


def helper(lines):
    """`S3TestHelper` without the provider: the shim says when a secret is created."""
    text = "\n".join(lines)
    text = re.sub(r"struct TestS3SecretFunctions.*?\n};\n", "", text, flags=re.S)
    text = text.replace(
        "S3ProviderRefreshHook::S3ProviderRefreshHook(",
        "void RdRecordProviderCall(const string &test_id, const string &key_id) {\n"
        "\tRecordProviderCall(test_id, key_id);\n}\n\n"
        "S3ProviderRefreshHook::S3ProviderRefreshHook(", 1,
    )
    return text.split("\n")


class Build:
    def __init__(self, options):
        self.out = options.out
        self.source = options.source / "test/unittest"
        duckdb = options.duckdb
        self.common = [
            "clang++", "-std=c++17", "-O1", "-w", "-DCATCH_CONFIG_NO_POSIX_SIGNALS", f"-I{SHIM}",
            f"-I{self.out}", f"-I{self.source}", f"-I{duckdb}/src/include",
            f"-I{duckdb}/third_party/catch", f"-I{duckdb}/third_party/httplib",
            f"-I{duckdb}/third_party", f"-I{options.openssl}/include",
        ]
        self.pch = self.out / "shim.pch"
        self.excluded = []

    def run(self, arguments):
        return subprocess.run(arguments, capture_output=True, text=True)

    def compile(self, source, object, shim=True):
        extra = ["-include-pch", str(self.pch)] if shim else []
        done = self.run([*self.common, *extra, "-c", str(source), "-o", str(object)])
        if done.returncode:
            sys.exit(f"{source}\n{done.stderr[:6000]}")
        return object

    def adapt(self, path):
        """Removes what does not compile until the rest does."""
        lines = prepared(path)
        if path.name == "s3_test_helper.cpp":
            lines = helper(lines)
        target = self.out / path.name
        while True:
            target.write_text("\n".join(lines))
            done = self.run([
                *self.common, "-include-pch", str(self.pch), "-fsyntax-only", "-ferror-limit=0",
                "-fno-caret-diagnostics", "-fdiagnostics-format=clang", str(target),
            ])
            if not done.returncode:
                break
            # An error in a header belongs to the line of this file that led there.
            wrong = {
                int(number) - 1
                for number in re.findall(rf"^{re.escape(str(target))}:(\d+):\d+: (?:fatal )?(?:error|note)", done.stderr, re.M)
                if re.search(rf"^{re.escape(str(target))}:{number}:\d+: (?:fatal )?error", done.stderr, re.M)
            } or {
                int(number) - 1
                for number in re.findall(rf"^{re.escape(str(target))}:(\d+):\d+: note", done.stderr, re.M)
            }
            removed = False
            parts = []
            for start, end in blocks(lines):
                inner = members(lines, start, end) if re.match(r"struct|class", lines[start]) else []
                inside = {number for first, last in inner for number in range(first, last + 1)}
                own = wrong.intersection(range(start, end + 1)) - inside
                parts += [(start, end)] if own or not inner else inner
            for start, end in reversed(parts):
                if wrong.intersection(range(start, end + 1)):
                    reason = next(
                        (m[2] for m in re.finditer(rf"^{re.escape(str(target))}:(\d+):\d+: (?:fatal )?error: (.*)$", done.stderr, re.M)
                         if start <= int(m[1]) - 1 <= end), "")
                    self.excluded.append(f"{path.name}: {name_of(lines[start:end + 1])}: {reason}")
                    lines[start : end + 1] = [""] * (end - start + 1)
                    removed = True
            if not removed:
                sys.exit(f"{path}\n{done.stderr[:6000]}")
        return self.compile(target, self.out / (path.stem + ".o"))

    def link(self, options):
        done = self.run([*self.common, "-x", "c++-header", str(SHIM / "shim.hpp"), "-o", str(self.pch)])
        if done.returncode:
            sys.exit(done.stderr[:6000])
        tests = sorted([*self.source.glob("s3/*.cpp"), *self.source.glob("http/*.cpp")])
        server = next(path for path in tests if path.name == "mock_s3_server.cpp")
        tests.remove(server)
        with ThreadPoolExecutor(options.jobs) as pool:
            jobs = [
                pool.submit(self.compile, server, self.out / "mock_s3_server.o", False),
                pool.submit(self.compile, self.source / "main.cpp", self.out / "main.o", False),
                pool.submit(self.compile, SHIM / "shim.cpp", self.out / "shim.o"),
                *[pool.submit(self.adapt, path) for path in tests],
            ]
            objects = [str(job.result()) for job in jobs]
        release = options.duckdb / "build/release"
        archives = [str(release / "src/libduckdb_static.a"), *map(str, release.glob("extension/*/*.a"))]
        archives += map(str, release.glob("third_party/**/*.a"))
        program = self.out / "unittest_httpfs"
        done = self.run([
            "clang++", *objects, str(options.library), *archives, f"-L{options.openssl}/lib", "-lssl", "-lcrypto",
            "-framework", "Security", "-framework", "CoreFoundation", "-framework", "SystemConfiguration",
            f"-Wl,-rpath,{options.library.parent}", "-o", str(program),
        ])
        if done.returncode:
            sys.exit(done.stderr[:6000])
        (self.out / "excluded.txt").write_text("\n".join(sorted(self.excluded)) + "\n")
        return program


# What our engine does otherwise on purpose, see conformance/divergences.md: the test, the
# section (any, if empty) and the reason.
KNOWN = [
    ("HTTP request sessions merge configured headers once", "", "header names are sent in lower case"),
    ("R2 upload request geometry", "fixed geometry mock rejects a larger final part",
     "a large write is split into parts of the planned size, so the final part is never larger"),
    ("S3 upload lifecycle safety", "skipped close destruction does not publish",
     "a file that is dropped before it is closed is aborted, its parts do not stay behind"),
    ("S3 upload lifecycle safety", "destructors do not finalize during exception unwinding", "as above"),
    ("S3 upload lifecycle safety", "abort failures are secondary and stable",
     "parts are uploaded while the writer goes on, so a later call reports that one failed"),
    ("S3 upload lifecycle safety", "late initialization success is aborted after a concurrent local failure",
     "writes take turns: the first one succeeds, and only the wrong one fails"),
    ("S3 upload lifecycle safety", "ambiguous initialization suppresses abort after a concurrent local failure",
     "as above, and the error is that of the request"),
]


def failures(case):
    """The sections of a test with assertions that failed, and what those say."""
    def walk(element, sections):
        for child in element:
            if child.tag == "Section":
                yield from walk(child, [*sections, child.get("name")])
            elif child.tag in ("Expression", "Exception", "Failure", "FatalErrorCondition"):
                if child.get("success") != "true":
                    text = (child.findtext("Expanded") or child.text or "").strip()
                    line = f"{pathlib.Path(child.get('filename', '')).name}:{child.get('line')}"
                    yield " > ".join(sections), f"{line}: {(child.findtext('Original') or '').strip()} => {text}"
    yield from walk(case, [])


def run(program, out):
    """Runs the tests and tells which failures are not known ones."""
    report = out / "run.xml"
    with open(out / "run.out", "w") as output:
        code = subprocess.run([str(program), "-r", "xml", "-o", str(report)], stdout=output, stderr=output, cwd=out,
                              env={**os.environ, "TZ": "UTC"}, timeout=600).returncode
    text = report.read_text(errors="replace")
    # The program's own progress lines are mixed into the report.
    text = re.sub(r"\[\d+/\d+\] \(\d+%\): .*? took [\d.]+s", "", text)
    text = re.sub(r"[\x00-\x08\x0b\x0c\x0e-\x1f]", "?", text[text.index("<?xml"):])
    if "</Catch>" not in text:
        sys.exit(f"The tests ended early with {code}, see {out}")
    counts = {"passed": 0, "known": 0, "failed": 0}
    for case in ElementTree.fromstring(text[: text.rindex("</Catch>") + 8]).iter("TestCase"):
        name, result = case.get("name"), "passed"
        for section, message in failures(case):
            known = any(name == test and part in section for test, part, _ in KNOWN)
            if known:
                result = "known" if result == "passed" else result
            else:
                result = "failed"
                print(f"{name} > {section}\n    {message[:500]}")
        counts[result] += 1
    print(", ".join(f"{count} {result}" for result, count in counts.items()))
    return counts["failed"]


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    for name in ("source", "duckdb", "library", "openssl", "out"):
        parser.add_argument(f"--{name}", type=lambda text: pathlib.Path(text).resolve(), required=True)
    parser.add_argument("--jobs", type=int, default=min(4, os.cpu_count()))
    options = parser.parse_args()
    options.out.mkdir(parents=True)
    build = Build(options)
    program = build.link(options)
    tests = [line for line in build.excluded if "TEST_CASE" in line]
    print(f"{len(tests)} tests left out, see {options.out / 'excluded.txt'}")
    sys.exit(bool(run(program, options.out)))


if __name__ == "__main__":
    main()
