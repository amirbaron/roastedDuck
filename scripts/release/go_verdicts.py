"""Read the verdicts of a Go test binary that ran with -test.v=test2json."""
import re

# Go marks its own lines with \x16. Unmarked lines of the same form are output of a test: some tests start
# the binary again and log what it prints.
STARTED = re.compile(r"\x16[ \t]*=== RUN[ \t]+(\S+)")
FINISHED = re.compile(r"\x16[ \t]*--- (PASS|FAIL|SKIP): (\S+) \(")


def read_verdicts(text):
    """The names of the tests that started, and the verdict (pass, fail, skip) of each that finished."""
    started, finished = set(), {}
    for name in STARTED.findall(text):
        assert name not in started, "Started twice: " + name
        started.add(name)
    for verdict, name in FINISHED.findall(text):
        assert name not in finished, "Finished twice: " + name
        finished[name] = verdict.lower()
    return started, finished
