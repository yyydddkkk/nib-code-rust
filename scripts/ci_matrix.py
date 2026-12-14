"""Plan Rust integration tests offline; no builds or test execution.

    python3 scripts/ci_matrix.py
    python3 scripts/ci_matrix.py --platform macos --seconds timings.json

Default output is linux=... and macos=... (compact JSON per line). Selecting
one platform emits just its JSON for ci_e2e_groups.py. Optional timings are
a JSON object like {"tests/parity/test_tui.py": 15.2}, replacing seed data.
"""
import argparse
import json
import math
from pathlib import Path
import re

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_SECONDS = 10
LINUX_SHARDS = 6
MACOS_GROUPS = 3

# Initial estimates, not measurements. Allow more time for PTY, mock server
# and process-heavy fixtures than for short record/CLI checks. Zig timings
# aren't directly transferable: Rust groups different cases per script.
SECONDS = {
    "tests/parity/test_background.py": 15,
    "tests/parity/test_cli_release.py": 8,
    "tests/parity/test_config_auth.py": 8,
    "tests/parity/test_extensions.py": 6,
    "tests/parity/test_files.py": 10,
    "tests/parity/test_platform_process.py": 12,
    "tests/parity/test_provider_protocols.py": 20,
    "tests/parity/test_provider_streaming.py": 12,
    "tests/parity/test_provider_summary.py": 3,
    "tests/parity/test_replay_images.py": 16,
    "tests/parity/test_sandbox_run.py": 8,
    "tests/parity/test_session_compat.py": 4,
    "tests/parity/test_session_context.py": 8,
    "tests/parity/test_session_log.py": 5,
    "tests/parity/test_session_metrics.py": 3,
    "tests/parity/test_tui.py": 22,
    "tests/parity/test_user_images.py": 6,
}


def discover_tests(root):
    tests = []
    for relative in ("tests", "tests/parity"):
        directory = root / relative
        kind = "parity" if relative == "tests/parity" else "top-level"
        if directory.is_symlink():
            raise ValueError(f"Invalid {kind} directory: {directory}")
        paths = sorted(directory.glob("test_*.py"))
        if not paths and kind == "parity":
            raise ValueError(f"No parity scripts in {directory}")
        for path in paths:
            if (not re.fullmatch(r"test_\w+\.py", path.name) or not path.is_file()
                    or path.is_symlink() or path.resolve().parent != root.resolve() / relative):
                raise ValueError(f"Invalid {kind} script: {path}")
            tests.append(path.relative_to(root).as_posix())
    return sorted(tests)


def balanced_groups(tests, seconds, count=4):
    if count < 1:
        raise ValueError("Group count must be positive")
    if len(set(tests)) != len(tests):
        raise ValueError("Duplicate test script")
    if not isinstance(seconds, dict) or any(
        type(value) not in (int, float) or value <= 0 or not math.isfinite(value)
        for value in seconds.values()
    ):
        raise ValueError("Expected a mapping of scripts to positive finite seconds")

    groups = [[] for _ in range(min(count, len(tests)))]
    totals = [0] * len(groups)
    for test in sorted(tests, key=lambda t: (-seconds.get(t, DEFAULT_SECONDS), t)):
        index = min(range(len(groups)), key=totals.__getitem__)
        groups[index].append(test)
        totals[index] += seconds.get(test, DEFAULT_SECONDS)
    return groups


def named_groups(tests, seconds, count):
    return {f"group-{index}": group
            for index, group in enumerate(balanced_groups(tests, seconds, count))}


def shards(tests, seconds, count):
    return {"include": [
        {"name": name, "test": " ".join(group)}
        for name, group in named_groups(tests, seconds, count).items()
    ]}


def matrices(tests, seconds):
    # Rust scripts gate platform-specific cases internally, not entire files.
    return {
        "linux": shards(tests, seconds, LINUX_SHARDS),
        "macos": shards(tests, seconds, MACOS_GROUPS),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--platform", choices=("linux", "macos"))
    parser.add_argument("--seconds", type=Path)
    args = parser.parse_args()
    try:
        seconds = json.loads(args.seconds.read_text()) if args.seconds else SECONDS
        plans = matrices(discover_tests(ROOT), seconds)
    except (OSError, ValueError, OverflowError) as error:
        parser.error(str(error))
    for platform, matrix in plans.items():
        if args.platform is None or platform == args.platform:
            prefix = "" if args.platform else platform + "="
            print(prefix + json.dumps(matrix, separators=(",", ":")))


if __name__ == "__main__":
    main()
