#!/usr/bin/env python3
"""Differential test of a shell binary against DuckDB's C++ CLI.

Runs both binaries on the same cases and compares stdout, stderr, the exit code and the
files each case writes, byte for byte. A case runs in a scratch directory at the same path
for both binaries, with argv[0] `duckdb` and an empty `HOME`, so paths and the program
name print the same. Each engine is launched through the same scratch symlink because
Linux binary translation can replace argv[0] with the executable path. Anything else
that legitimately varies between two runs (timings) is
masked by the case's own `normalize` rules.

Usage: scripts/shell-diff.py --binary ROASTEDDUCK --reference DUCKDB [-k SUBSTRING] [--show]
                             [--jobs N] [--work DIR] [CASES.toml ...]

Cases live in TOML files (default: scripts/shell-diff/*.toml), one `[[case]]` table each:

  name       unique name (required)
  args       command-line arguments (after argv[0])
  stdin      text fed to standard input (default: none, stdin is /dev/null)
  encoding   how stdin, files and arguments are encoded (default utf-8; latin-1 writes the bytes
             \u0000-ÿ stand for, to feed invalid UTF-8)
  merged     standard error goes to the same pipe as standard output, to compare how
             the two interleave (the buffering of stdout)
  interrupt_after  seconds after which the shell gets SIGINT (Ctrl-C)
  known      why the case differs (an engine difference recorded in docs/work-queue.md):
             it is listed but does not count as a failure (--show prints it in full)
  files      {name = content} written to the scratch directory first
  home       {name = content} written to the empty HOME first (e.g. `.duckdbrc`)
  env        extra environment variables
  normalize  [[regex, replacement], ...] applied to both outputs before comparing
  vary       {key = [values]}: one case per value, `{key}` in name/args/stdin replaced
  pty        run under a pseudo-terminal: `keys` is a list of strings sent one at a time
             (numbers wait that many seconds); `cols`/`rows` set the window size;
             `resize` = [[after_key_index, cols, rows], ...] resizes mid-session
  startup_wait_for  require this output before sending the first key (bounded by
             startup_timeout, default five seconds); a missing marker fails the case
"""
import argparse
import concurrent.futures
import difflib
import fcntl
import glob
import itertools
import os
import pty
import re
import select
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time
import tomllib

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ARTIFACTS = os.path.join(ROOT, ".context", "artifacts")
LOCAL = os.environ.get("CONDUCTOR_IS_LOCAL") == "1"
DEFAULT_WORK = os.path.join(
    os.environ.get("TMP_ROOT") or (ARTIFACTS if LOCAL else tempfile.gettempdir()), "shell-diff")
REF = os.environ.get("REF", os.path.join(ARTIFACTS, "duckdb-src", "duckdb-2.0.1"))
# Files whose bytes depend on the library (database files hold its version): compared by
# existence only.
OPAQUE_SUFFIXES = (".db", ".duckdb", ".wal", ".parquet")


class TerminalQueryResponder:
    """Minimal terminal replies, retaining queries split across PTY reads.

    DA1 without an OSC 11 reply reports a terminal without background-color
    support. Both shells can then finish detection without its five-second
    timeout. The original query bytes remain in the captured transcript.
    """

    QUERY = re.compile(rb"\x1b\[(?:6n|0?c)")

    def __init__(self):
        self.pending = b""

    def feed(self, data):
        data = self.pending + data
        replies = []
        consumed = 0
        for query in self.QUERY.finditer(data):
            replies.append(b"\x1b[1;1R" if query[0].endswith(b"6n") else b"\x1b[?1;2c")
            consumed = query.end()
        # The longest recognized query is four bytes. Keep at most its partial
        # prefix, excluding queries we have already answered.
        self.pending = data[max(consumed, len(data) - 3):]
        return b"".join(replies)


def expand(cases):
    """Expands `vary` into one case per combination of values."""
    for case in cases:
        vary = case.pop("vary", None)
        if not vary:
            yield case
            continue
        keys = list(vary)
        for values in itertools.product(*(vary[k] for k in keys)):
            def sub(text):
                for key, value in zip(keys, values):
                    text = text.replace("{" + key + "}", str(value))
                return text
            new = dict(case)
            new["name"] = sub(case["name"])
            if "args" in case:
                new["args"] = [sub(a) for a in case["args"]]
            if "stdin" in case:
                new["stdin"] = sub(case["stdin"])
            if "keys" in case:
                new["keys"] = [sub(k) if isinstance(k, str) else k for k in case["keys"]]
            yield new


def prepare(work, case):
    if os.path.exists(work):
        shutil.rmtree(work)
    os.makedirs(work)
    home = os.path.join(work, "home")
    os.mkdir(home)
    os.symlink(os.path.join(REF, "data"), os.path.join(work, "data"))
    for name, content in case.get("files", {}).items():
        path = os.path.join(work, name)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "wb") as f:
            f.write(content.encode(case.get("encoding", "utf-8")))
    for name, content in case.get("home", {}).items():
        with open(os.path.join(home, name), "w") as f:
            f.write(content)
    tmp = os.path.join(work, "tmp")
    os.mkdir(tmp)
    # `.web` and `FORMAT WEB` open a page: do nothing instead.
    openers = os.path.join(work, ".openers")
    os.mkdir(openers)
    for name in ("open", "xdg-open"):
        os.symlink("/usr/bin/true", os.path.join(openers, name))
    env = {"PATH": openers + ":/usr/bin:/bin:/usr/sbin:/sbin", "HOME": home, "LANG": "en_US.UTF-8",
           "TMPDIR": tmp, "TZ": "UTC"}
    env.update(case.get("env", {}))
    return home, env


def written_files(work, case):
    """The files a run left in its scratch directory (besides the case's own inputs)."""
    given = set(case.get("files", {}))
    result = {}
    for dirpath, dirnames, filenames in os.walk(work):
        dirnames[:] = [d for d in dirnames if not os.path.islink(os.path.join(dirpath, d))]
        for name in filenames:
            path = os.path.join(dirpath, name)
            rel = os.path.relpath(path, work)
            if rel in given or os.path.islink(path):
                continue
            if rel.startswith("home/") and rel[5:] in case.get("home", {}):
                continue
            with open(path, "rb") as f:
                header = f.read(12)
                if rel.endswith(OPAQUE_SUFFIXES) or ".wal" in rel or rel.endswith(".tmp") or header[8:12] == b"DUCK":
                    result[rel] = b"<opaque>"
                else:
                    result[rel] = header + f.read()
    return result


def run_pipe(binary, work, case):
    work = os.path.abspath(work)
    _, env = prepare(work, case)
    executable = os.path.join(work, ".shell-executable")
    os.symlink(binary, executable)
    stdin = case.get("stdin")
    encoding = case.get("encoding", "utf-8")
    arguments = [argument.encode(encoding) for argument in ["duckdb"] + case.get("args", [])]
    process = subprocess.Popen(arguments, executable=executable,
                               stdin=subprocess.PIPE if stdin is not None else subprocess.DEVNULL,
                               stdout=subprocess.PIPE,
                               stderr=subprocess.STDOUT if case.get("merged") else subprocess.PIPE,
                               cwd=work, env=env)
    data = stdin.encode(encoding) if stdin is not None else None
    if "interrupt_after" in case:
        # Ctrl-C while the input is being processed: write it, wait, send SIGINT.
        if data is not None:
            process.stdin.write(data)
            process.stdin.flush()
        time.sleep(case["interrupt_after"])
        process.send_signal(signal.SIGINT)
        data = None
    try:
        stdout, stderr = process.communicate(data, timeout=case.get("timeout", 60))
    except subprocess.TimeoutExpired:
        process.kill()
        process.communicate()
        raise
    return {"stdout": stdout, "stderr": stderr or b"", "exit": process.returncode,
            "files": written_files(work, case)}


def run_pty(binary, work, case):
    work = os.path.abspath(work)
    _, env = prepare(work, case)
    executable = os.path.join(work, ".shell-executable")
    os.symlink(binary, executable)
    env.setdefault("TERM", "xterm-256color")
    cols, rows = case.get("cols", 100), case.get("rows", 30)
    pid, fd = pty.fork()
    if pid == 0:
        os.chdir(work)
        os.execve(executable, ["duckdb"] + case.get("args", []), env)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    out = bytearray()
    terminal = TerminalQueryResponder()

    def drain(timeout):
        end = time.time() + timeout
        while True:
            remaining = end - time.time()
            if remaining <= 0:
                return True
            ready, _, _ = select.select([fd], [], [], remaining)
            if not ready:
                return True
            try:
                data = os.read(fd, 65536)
            except OSError:
                return False
            if not data:
                return False
            out.extend(data)
            reply = terminal.feed(data)
            if reply:
                os.write(fd, reply)

    resizes = {r[0]: (r[1], r[2]) for r in case.get("resize", [])}
    wait_timeouts = []
    alive = drain(case.get("startup", 1.0))
    if "startup_wait_for" in case:
        marker = case["startup_wait_for"].encode()
        deadline = time.monotonic() + case.get("startup_timeout", 5.0)
        while alive and marker not in out and time.monotonic() < deadline:
            alive = drain(min(0.1, max(0, deadline - time.monotonic())))
        if marker not in out:
            wait_timeouts.append("startup: " + case["startup_wait_for"])
    for index, key in enumerate(case["keys"] if not wait_timeouts else []):
        if index in resizes:
            cols, rows = resizes[index]
            fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
            os.kill(pid, signal.SIGWINCH)
            alive = drain(0.3)
        if not alive:
            break
        if isinstance(key, (int, float)):
            alive = drain(key)
            continue
        if isinstance(key, dict) and "wait_for" in key:
            marker = key["wait_for"].encode()
            deadline = time.monotonic() + key.get("timeout", 5.0)
            while alive and marker not in out and time.monotonic() < deadline:
                alive = drain(min(0.1, max(0, deadline - time.monotonic())))
            if marker not in out:
                wait_timeouts.append(key["wait_for"])
            continue
        os.write(fd, key.encode())
        alive = drain(case.get("delay", 0.3))
    if alive:
        drain(case.get("tail", 1.0))
    status = None
    for _ in range(50):
        done, status = os.waitpid(pid, os.WNOHANG)
        if done:
            break
        time.sleep(0.05)
    else:
        os.kill(pid, signal.SIGKILL)
        _, status = os.waitpid(pid, 0)
        status = -1
    os.close(fd)
    code = os.waitstatus_to_exitcode(status) if status not in (None, -1) else "killed"
    result = {"stdout": bytes(out), "stderr": b"", "exit": code, "files": written_files(work, case)}
    if wait_timeouts:
        result["wait_timeouts"] = wait_timeouts
    return result


def normalize(result, case):
    # The reference CLI is built from a source tarball, without the release's version. The
    # product's name in the startup text and `-version` is ours.
    rules = [(re.compile(rb"(?:DuckDB|roastedDuck) (?=v\d)"), b"PRODUCT "),
             (re.compile(rb"\(DuckDB-compatible, "), b"("),
             (re.compile(rb"v0\.0\.1 \(Unknown Version\)|v1\.5\.6 \(Variegata\)|v2\.0\.1 \(Cyanoptera\)"), b"VERSION")]
    if case.get("pty"):
        # The terminal of macOS repeats the return of a newline now and then, for either shell.
        rules.append((re.compile(rb"\r\r\n"), b"\r\n"))
    rules += [(re.compile(p.encode()), r.encode()) for p, r in case.get("normalize", [])]
    out = dict(result)
    for key in ("stdout", "stderr"):
        data = result[key]
        for pattern, repl in rules:
            data = pattern.sub(repl, data)
        out[key] = data
    files = {}
    for name, data in result["files"].items():
        for pattern, repl in rules:
            data = pattern.sub(repl, data)
        files[name] = data
    out["files"] = files
    return out


def run_case(case, binary, reference, work_root, index):
    # Two invocations may run the same case number. Only delete scratch
    # directories created by this invocation.
    work = tempfile.mkdtemp(prefix=f"case-{index}-", dir=work_root)
    runner = run_pty if case.get("pty") else run_pipe
    try:
        ref = normalize(runner(reference, work, case), case)
        got = normalize(runner(binary, work, case), case)
    except subprocess.TimeoutExpired as ex:
        return case, None, None, f"timeout: {ex}"
    finally:
        if os.path.exists(work):
            shutil.rmtree(work)
    if ref.get("wait_timeouts") or got.get("wait_timeouts"):
        return case, ref, got, "output readiness timeout"
    return case, ref, got, None


def show_bytes(label, data):
    print(f"--- {label} ({len(data)} bytes)")
    for line in data.decode("utf-8", "backslashreplace").split("\n"):
        print("  " + repr(line)[1:-1])


def split_hint(trace):
    frames, marker, hint = trace.partition(b"\nhint: ")
    return frames, marker + hint


def known_difference_allowed(case, ref, got):
    if "known" not in case:
        return False
    if case.get("known_scope") != "native_stack_trace":
        return True
    if {k: v for k, v in ref.items() if k != "stderr"} != {k: v for k, v in got.items() if k != "stderr"}:
        return False
    marker = b"\n\nStack Trace:\n"
    if ref["stderr"].count(marker) != 1 or got["stderr"].count(marker) != 1:
        return False
    left, left_trace = ref["stderr"].split(marker, 1)
    right, right_trace = got["stderr"].split(marker, 1)
    # The shell's last words follow the frames.
    left_trace, left_hint = split_hint(left_trace)
    right_trace, right_hint = split_hint(right_trace)
    if left != right or left_hint != right_hint:
        return False

    def native_frames(data):
        lines = [line for line in data.splitlines() if line.strip()]
        # Linux execinfo emits module(symbol+offset) [address] instead of
        # numbered frames. Only the already-declared native-frame exception
        # permits this shape; message bytes, exits and other channels above
        # must still match exactly.
        if lines and all(re.fullmatch(rb"(?:/[^\r\n]*|duckdb)\([^()\r\n]*\) \[0x[0-9a-fA-F]+\]", line)
                         for line in lines):
            return True
        frames = []
        for line in lines:
            frame = re.match(rb"^\s*(\d+)(?:\s+|:\s+)\S.*$", line)
            if frame:
                frames.append(int(frame[1]))
            elif not frames or not re.match(rb"^\s+at .+:\d+(?::\d+)?$", line):
                return False
        return bool(frames) and frames == list(range(len(frames)))

    return native_frames(left_trace) and native_frames(right_trace)


def report(case, ref, got):
    print(f"=== {case['name']}")
    for key in ("stdout", "stderr"):
        if ref[key] != got[key]:
            print(f"--- {key}")
            a = [repr(l)[1:-1] for l in ref[key].decode("utf-8", "backslashreplace").split("\n")]
            b = [repr(l)[1:-1] for l in got[key].decode("utf-8", "backslashreplace").split("\n")]
            for line in itertools.islice(difflib.unified_diff(a, b, "duckdb", "binary", n=1, lineterm=""), 2, 80):
                print(line)
    if ref["exit"] != got["exit"]:
        print(f"--- exit code: duckdb {ref['exit']}, binary {got['exit']}")
    if ref["files"] != got["files"]:
        for name in sorted(set(ref["files"]) | set(got["files"])):
            a, b = ref["files"].get(name), got["files"].get(name)
            if a != b:
                print(f"--- file {name}: duckdb {a!r:.300}\n    binary {b!r:.300}")


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--binary", required=True)
    parser.add_argument("--reference", required=True)
    parser.add_argument("-k", dest="filter", action="append", default=[],
                        help="run only cases whose name contains this (repeatable)")
    parser.add_argument("--show", action="store_true", help="print both outputs of every case run")
    parser.add_argument("--jobs", type=int, default=2 if LOCAL else 4)
    parser.add_argument("--work", default=DEFAULT_WORK)
    parser.add_argument("files", nargs="*")
    args = parser.parse_args()

    files = args.files or sorted(glob.glob(os.path.join(ROOT, "scripts/shell-diff/*.toml")))
    cases = []
    for path in files:
        with open(path, "rb") as f:
            cases.extend(expand(tomllib.load(f).get("case", [])))
    names = [c["name"] for c in cases]
    duplicates = {n for n in names if names.count(n) > 1}
    if duplicates:
        sys.exit(f"duplicate case names: {sorted(duplicates)}")
    if args.filter:
        cases = [c for c in cases if any(f in c["name"] for f in args.filter)]

    if not cases:
        parser.error("no shell cases matched")
    if LOCAL and not os.environ.get("TMP_ROOT") and args.work == DEFAULT_WORK and not os.path.isdir(ARTIFACTS):
        parser.error("workspace artifact storage is unavailable")
    binary, reference = os.path.abspath(args.binary), os.path.abspath(args.reference)
    os.makedirs(args.work, exist_ok=True)
    differ = known = 0
    # Pseudo-terminal sessions depend on timing and fork: they run one at a time, after the
    # others.
    piped = [(i, c) for i, c in enumerate(cases) if not c.get("pty")]
    sessions = [(i, c) for i, c in enumerate(cases) if c.get("pty")]
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs) as pool:
        futures = [pool.submit(run_case, case, binary, reference, args.work, i) for i, case in piped]
        results = (f.result() for f in futures)
        results = itertools.chain(results, (run_case(case, binary, reference, args.work, i)
                                            for i, case in sessions))
        for case, ref, got, error in results:
            if error:
                differ += 1
                print(f"=== {case['name']}\n--- {error}")
                continue
            if args.show:
                print(f"=== {case['name']} (exit duckdb {ref['exit']}, binary {got['exit']})")
                show_bytes("duckdb stdout", ref["stdout"])
                show_bytes("duckdb stderr", ref["stderr"])
                if ref != got:
                    show_bytes("binary stdout", got["stdout"])
                    show_bytes("binary stderr", got["stderr"])
            if ref != got and known_difference_allowed(case, ref, got) and not args.show:
                known += 1
                print(f"=== {case['name']}: known difference: {case['known']}")
            elif ref != got:
                differ += 1
                report(case, ref, got)
            sys.stdout.flush()
    print(f"{differ} of {len(cases)} cases differ" + (f" ({known} more as known)" if known else ""))
    sys.exit(1 if differ else 0)


if __name__ == "__main__":
    main()
