"""Run a complete offline matrix from the repository root, or one named shard.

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
        raise ValueError("Duplicate test script")
    expected = set(discover_tests(Path.cwd()))
    if set(tests) != expected:
        raise ValueError(f"Unexpected scripts: {sorted(set(tests) - expected)}; "
                         f"missing scripts: {sorted(expected - set(tests))}")
    return groups


def profile(test):
    return "release" if test == "tests/parity/test_cli_release.py" else "debug"


def test_environment(home, test, toolchain=None):
    # Don't pass ambient provider configuration or credentials to fixtures.
    keep = {"PATH", "LANG", "LC_ALL", "TERM"}
    env = {key: value for key, value in os.environ.items() if key in keep}
    if test == "tests/parity/test_platform_process.py" and toolchain:
        env["NIB_TEST_LOCAL_RUST_TOOLCHAIN"] = str(toolchain)
    env.update(HOME=home, USERPROFILE=home, NO_PROXY="localhost,127.0.0.1,::1")
    if test:
        env["NIB_TEST_BIN"] = str(Path.cwd() / "target" / profile(test) / "nib")
    for key in ("NIB_HOME", "CODEX_HOME", "CLAUDE_CONFIG_DIR", "XDG_CONFIG_HOME",
                "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR",
                "TMPDIR", "TMP", "TEMP"):
        directory = Path(home) / key.lower()
        directory.mkdir(mode=0o700)
        env[key] = str(directory)
    return env


def logged(command, env, log):
    with log.open("wb") as output:
        try:
            return subprocess.run(command, env=env, stdin=subprocess.DEVNULL,
                                  stdout=output, stderr=subprocess.STDOUT).returncode
        except OSError as error:
            output.write(str(error).encode())
            return 127


def run_group(tests, logs, toolchain=None):
    durations = {}
    failed = []
    for test in tests:
        print(f"Running {test}", flush=True)
        started = time.monotonic()
        prefix = "" if test.startswith("tests/parity/") else "top-"
        log = logs / (prefix + Path(test).name + ".log")
        with tempfile.TemporaryDirectory() as home:
            status = logged([sys.executable, "-B", "-u", test],
                            test_environment(home, test, toolchain), log)
        durations[test] = max(0.001, round(time.monotonic() - started, 3))
        print(f"Duration: {test} {durations[test]:.3f}s", flush=True)
        if status:
            failed.append((test, status, log))
    return failed, durations


def report_failure(test, status, log):
    print(f'FAIL: {test} (exit {status})\n{log.read_text(errors="replace")}', flush=True)


def run_groups(groups, logs, toolchain=None, timing_name="seconds.json"):
    with ThreadPoolExecutor(max_workers=len(groups)) as pool:
        results = list(pool.map(lambda group: run_group(group, logs, toolchain), groups.values()))
    failed = []
    durations = {}
    for failures, timings in results:
        failed.extend(failures)
        durations.update(timings)
    timing_log = logs / timing_name
    timing_log.write_text(json.dumps(durations, indent=2, sort_keys=True) + "\n")
    for failure in failed:
        report_failure(*failure)
    print(f"{len(durations)} scripts, {len(failed)} failed ({len(groups)} groups)")
    return bool(failed)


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
    timing_name = f"{args.group}-seconds.json" if args.group else "seconds.json"
    return run_groups(groups, logs, os.environ.get("NIB_TEST_LOCAL_RUST_TOOLCHAIN"), timing_name)


if __name__ == "__main__":
    sys.exit(main())
