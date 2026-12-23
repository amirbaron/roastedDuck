"""The wheels of a release, and the one that each supported Python installs."""

PLATFORMS = {"macos-arm64": "macosx_11_0_arm64", "linux-arm64": "manylinux_2_28_aarch64",
             "linux-amd64": "manylinux_2_28_x86_64"}
# One wheel uses the stable ABI and serves every Python from 3.12 on; 3.11 lacks a part of it.
WHEEL_BY_PYTHON = {"3.11": "cp311-cp311", "3.12": "cp312-abi3", "3.13": "cp312-abi3",
                   "3.14": "cp312-abi3", "3.15": "cp312-abi3"}
WHEELS = tuple(dict.fromkeys(WHEEL_BY_PYTHON.values()))
WHEEL_COUNT = len(WHEELS) * len(PLATFORMS)


def cell_name(python_version):
    """The directory of a Python's receipts."""
    return "cp" + python_version.replace(".", "")


WHEEL_BY_CELL = {cell_name(version): wheel for version, wheel in WHEEL_BY_PYTHON.items()}
CELLS = frozenset(WHEEL_BY_CELL)
CELL_COUNT = len(CELLS) * len(PLATFORMS)
