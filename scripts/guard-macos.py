#!/usr/bin/env python3
"""Bound one local macOS build or corpus run and its child processes.

Run from the repository with CARGO_TARGET_DIR set to the build volume, e.g.
python3 scripts/guard-macos.py nice -n 19 scripts/conformance.sh

For a small reproducer, put --probe before the command to sample more
frequently and stop the process group above 2 GiB instead of 24 GiB.
"""
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys

MIN_FREE_BYTES = 30 * 1024**3
MIN_MEMORY_LEVEL = 18
MAX_RSS_KIB = 24 * 1024**2
PROBE_RSS_KIB = 2 * 1024**2
MAX_THREADS = 1500


def machine_pressure(target):
    free = shutil.disk_usage(target).free
    if free < MIN_FREE_BYTES:
        return f"only {free // 1024**2} MiB free on the target volume"
    level = int(subprocess.check_output(["sysctl", "-n", "kern.memorystatus_level"]))
    if level < MIN_MEMORY_LEVEL:
        return f"memory level {level}%"
    return None


def group_pressure(group, rss_limit):
    # Match the new session's process group, never unrelated cargo or database
    # processes. ps -M on macOS lists one line per thread and a header.
    snapshot = subprocess.check_output(["ps", "-axo", "pgid=,pid=,rss="], text=True)
    members = []
    for row in snapshot.splitlines():
        pgid, pid, rss = map(int, row.split())
        if pgid == group:
            members.append((pid, rss))
    total = sum(rss for _, rss in members)
    if total > rss_limit:
        return f"group RSS {total // 1024} MiB"
    for pid, _ in members:
        result = subprocess.run(
            ["ps", "-M", "-p", str(pid)], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL
        )
        if result.returncode == 0 and len(result.stdout.splitlines()) > MAX_THREADS + 1:
            return f"pid {pid} exceeded {MAX_THREADS} threads"
    return None


def stop_group(group, sig):
    try:
        os.killpg(group, sig)
    except ProcessLookupError:
        pass


def main(command):
    probe = command[:1] == ["--probe"]
    if probe:
        command = command[1:]
    rss_limit = PROBE_RSS_KIB if probe else MAX_RSS_KIB
    if sys.platform != "darwin" or not command or not os.environ.get("CARGO_TARGET_DIR"):
        sys.exit("Use on macOS with CARGO_TARGET_DIR set and a command to run")
    target = Path(os.environ["CARGO_TARGET_DIR"]).resolve()
    reason = machine_pressure(target if target.exists() else target.parent)
    if reason:
        sys.exit(f"guard refused to start: {reason}")

    process = subprocess.Popen(command, start_new_session=True)
    try:
        while process.poll() is None:
            reason = machine_pressure(target if target.exists() else target.parent) or group_pressure(
                process.pid, rss_limit
            )
            if reason:
                print(f"guard stopped group {process.pid}: {reason}", file=sys.stderr)
                stop_group(process.pid, signal.SIGKILL)
                break
            try:
                process.wait(timeout=0.1 if probe else 1)
            except subprocess.TimeoutExpired:
                pass
    finally:
        if process.poll() is None:
            stop_group(process.pid, signal.SIGKILL)
        process.wait()
    return process.returncode if process.returncode >= 0 else 128 - process.returncode


if __name__ == "__main__":
    # A detached child session does not automatically receive the wrapper's
    # termination signals. Run the cleanup path even when its caller cancels.
    def cancel(signum, _frame):
        raise SystemExit(128 + signum)

    signal.signal(signal.SIGTERM, cancel)
    signal.signal(signal.SIGHUP, cancel)
    sys.exit(main(sys.argv[1:]))
