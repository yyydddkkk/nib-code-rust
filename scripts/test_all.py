"""Run the locked offline checks from any directory (Python 3.11+, Git, cached Rust
with rustfmt and Clippy). Linux needs /proc, GNU time, and working /usr/bin/bwrap
with user namespaces. Use a disposable runner with local loopback enabled.

    python3 scripts/test_all.py --dry-run
    python3 scripts/test_all.py --jobs 3
    python3 scripts/test_all.py --seconds target/ci-logs/RUN/seconds.json --group group-0

The default is all native groups. Reuse the same timings and job count for
every shard. Rust checks and builds run before each invocation's Python tests.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

sys.dont_write_bytecode = True
import ci_e2e_groups as runner
import ci_matrix as ci


def rust_steps(platform):
    native = {
        "linux": "native_pending_tcp_connect_cancellation_releases_socket",
        "macos": "macos_transport_resource_soak",
    }[platform]
    return {
        "fmt": ["cargo", "fmt", "--check"],
        "check": ["cargo", "check", "--locked", "--offline"],
        "clippy": ["cargo", "clippy", "--locked", "--offline", "--all-targets", "--", "-D", "warnings"],
        "test": ["cargo", "test", "--locked", "--offline"],
        "native": ["cargo", "test", "--locked", "--offline", "--bin", "nib",
                   "provider::transport::tests::" + native, "--", "--ignored", "--exact", "--test-threads=1"],
        "debug": ["cargo", "build", "--locked", "--offline", "--bins", "--examples"],
        "release": ["cargo", "build", "--locked", "--offline", "--release", "--bin", "nib"],
    }


def build_environment(home):
    env = runner.test_environment(home, None)
    for key, default in (("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")):
        env[key] = os.environ.get(key) or str(Path.home() / default)
    if "RUSTUP_TOOLCHAIN" in os.environ:
        env["RUSTUP_TOOLCHAIN"] = os.environ["RUSTUP_TOOLCHAIN"]
    env.update(CARGO_TARGET_DIR=str(ci.ROOT / "target"), CARGO_NET_OFFLINE="true",
               RUSTUP_AUTO_INSTALL="0")
    return env


def linux_prerequisites(tests, env):
    if not Path("/proc/net/tcp").is_file():
        raise ValueError("Native Linux cancellation test requires /proc/net/tcp")
    if "tests/parity/test_files.py" in tests and not os.access("/usr/bin/time", os.X_OK):
        raise ValueError("Linux read fixture requires /usr/bin/time")
    if tests.intersection({"tests/parity/test_background.py", "tests/parity/test_platform_process.py"}):
        if not os.access("/usr/bin/bwrap", os.X_OK):
            raise ValueError("Linux process fixtures require /usr/bin/bwrap with user namespaces")
    if "tests/parity/test_platform_process.py" in tests:
        path = subprocess.check_output(["rustc", "--print", "sysroot"], text=True, env=env, timeout=10)
        root = Path(path.strip())
        if (not root.is_absolute() or not (root / "lib/rustlib").is_dir()
                or not all((root / name).is_file() for name in ("bin/cargo", "bin/rustc"))):
            raise ValueError("Expected an installed Rust toolchain for the Linux process fixture")
        return root.resolve(strict=True)


def run(platform, steps, groups, logs):
    failed = []
    with tempfile.TemporaryDirectory() as home:
        env = build_environment(home)
        tests = {test for group in groups.values() for test in group}
        toolchain = linux_prerequisites(tests, env) if platform == "linux" else None
        for name, command in steps.items():
            print("Running", *command, flush=True)
            log = logs / (name + ".log")
            status = runner.logged(command, env, log)
            if status:
                runner.report_failure(name, status, log)
                failed.append(name)
    if failed:
        print("Rust failures:", ", ".join(failed), flush=True)
    if "debug" in failed or "release" in failed:
        print("Not running scripts against missing or stale build outputs.")
        return True
    scripts_failed = runner.run_groups(groups, logs, toolchain)
    return scripts_failed or bool(failed)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--dry-run", action="store_true", help="print the plan without probing or running tools")
    parser.add_argument("--platform", choices=("linux", "macos"), help="cross-platform planning only")
    parser.add_argument("--seconds", type=Path, help="timings from a previous run")
    parser.add_argument("--jobs", type=int, help="number of concurrent groups")
    parser.add_argument("--group", help="run only this group, e.g. group-0")
    args = parser.parse_args()
    native = {"darwin": "macos", "linux": "linux"}.get(sys.platform)
    platform = args.platform or native
    if not platform or (not args.dry_run and platform != native):
        parser.error("execution requires native Linux or macOS")
    if sys.version_info < (3, 11):
        parser.error("Python 3.11+ is required")
    try:
        seconds = json.loads(args.seconds.read_text()) if args.seconds else ci.SECONDS
        os.chdir(ci.ROOT)
        jobs = args.jobs if args.jobs is not None else (
            ci.LINUX_SHARDS if platform == "linux" else ci.MACOS_GROUPS)
        groups = ci.named_groups(ci.discover_tests(ci.ROOT), seconds, jobs)
        if args.group is not None:
            if args.group not in groups:
                parser.error(f"unknown group: {args.group}")
            groups = {args.group: groups[args.group]}
        steps = rust_steps(platform)
        if args.dry_run:
            print(json.dumps(dict(platform=platform, rust=steps, groups=groups,
                                  profiles={t: runner.profile(t) for g in groups.values() for t in g}),
                             indent=2))
            return False
        parent = ci.ROOT / "target/ci-logs"
        parent.mkdir(parents=True, exist_ok=True)
        logs = Path(tempfile.mkdtemp(dir=parent))
        print(f"Logs: {logs}", flush=True)
        return run(platform, steps, groups, logs)
    except (OSError, ValueError, OverflowError, subprocess.SubprocessError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    sys.exit(main())
