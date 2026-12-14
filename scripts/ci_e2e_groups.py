"""Run a complete parity matrix from the repository root, or one named shard.

    cargo build --offline --locked --bins --examples
    cargo build --offline --locked --release --bin nib
    plan=$(python3 scripts/ci_matrix.py --platform macos)
    python3 scripts/ci_e2e_groups.py "$plan"

Use --group group-0 with a full plan to run only its first shard. Groups run
concurrently, scripts within each group serially. Logs go to e2e-logs/.
No builds or artifact handling are performed by this script.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from ci_matrix import LINUX_SHARDS, MACOS_GROUPS, discover_tests


def load_groups(matrix):
    entries = json.loads(matrix)["include"]
    limit = max(LINUX_SHARDS, MACOS_GROUPS)
    if not isinstance(entries, list) or not 1 <= len(entries) <= limit:
        raise ValueError(f"Expected one to {limit} nonempty groups")
    groups = {}
    for index, entry in enumerate(entries):
        name = f"group-{index}"
        if entry.get("name", name) != name:
            raise ValueError(f"Expected group name {name}")
        groups[name] = entry["test"].split()
        if not groups[name]:
            raise ValueError("Expected nonempty groups")
    tests = [test for group in groups.values() for test in group]
    if len(tests) != len(set(tests)):
        raise ValueError("Duplicate parity script")
    expected = set(discover_tests(Path.cwd()))
    if set(tests) != expected:
        raise ValueError(f"Unexpected scripts: {sorted(set(tests) - expected)}; "
                         f"missing scripts: {sorted(expected - set(tests))}")
    return groups


def test_environment(home, test):
    # Don't pass ambient provider configuration or credentials to fixtures.
    keep = {"PATH", "LANG", "LC_ALL", "TERM", "NIB_TEST_LOCAL_RUST_TOOLCHAIN"}
    env = {key: value for key, value in os.environ.items() if key in keep}
    profile = "release" if test == "tests/parity/test_cli_release.py" else "debug"
    env.update(HOME=home, USERPROFILE=home, NO_PROXY="localhost,127.0.0.1,::1",
               NIB_TEST_BIN=str(Path.cwd() / "target" / profile / "nib"))
    for key in ("NIB_HOME", "CODEX_HOME", "CLAUDE_CONFIG_DIR", "XDG_CONFIG_HOME",
                "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR",
                "TMPDIR", "TMP", "TEMP"):
        directory = Path(home) / key.lower()
        directory.mkdir(mode=0o700)
        env[key] = str(directory)
    return env


def run_group(tests, logs):
    failed = []
    for test in tests:
        print(f"Running {test}", flush=True)
        started = time.monotonic()
        log = logs / (Path(test).name + ".log")
        with tempfile.TemporaryDirectory() as home, log.open("wb") as output:
            result = subprocess.run([sys.executable, "-B", "-u", test],
                                    env=test_environment(home, test),
                                    stdout=output, stderr=subprocess.STDOUT)
        print(f"Duration: {test} {time.monotonic() - started:.3f}s", flush=True)
        if result.returncode:
            failed.append((test, result.returncode, log))
    return failed


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("matrix")
    parser.add_argument("--group")
    args = parser.parse_args()
    try:
        groups = load_groups(args.matrix)
        if args.group is not None:
            groups = {args.group: groups[args.group]}
    except (ValueError, KeyError, TypeError, AttributeError) as error:
        parser.error(str(error))

    logs = Path("e2e-logs")
    logs.mkdir(exist_ok=True)
    with ThreadPoolExecutor(max_workers=len(groups)) as pool:
        results = list(pool.map(lambda group: run_group(group, logs), groups.values()))
    failed = [failure for result in results for failure in result]
    for test, status, log in failed:
        print(f'FAIL: {test} (exit {status})\n{log.read_text(errors="replace")}', flush=True)
    print(f"{sum(map(len, groups.values()))} scripts, {len(failed)} failed ({len(groups)} groups)")
    return bool(failed)


if __name__ == "__main__":
    sys.exit(main())
