#!/usr/bin/env python3
"""Measure an explicitly selected macOS nib binary on offline, pure workloads."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import re
import subprocess
import tempfile
import time


WORKLOADS = {
    "version": (["--version"], None),
    "pure_js": (["js", "console.log(40+2)"], "42\n"),
}


def summary(values):
    ordered = sorted(values)
    return {"min": ordered[0], "p50": ordered[math.ceil(len(ordered) * .50) - 1],
            "p95": ordered[math.ceil(len(ordered) * .95) - 1], "max": ordered[-1]}


def sample(binary, args, expected, home):
    env = {"HOME": str(home), "USERPROFILE": str(home), "NIB_HOME": str(home / "nib"),
           "CODEX_HOME": str(home / "codex"), "PATH": "/usr/bin:/bin", "LC_ALL": "C"}
    start = time.perf_counter_ns()
    result = subprocess.run(["/usr/bin/time", "-l", str(binary), *args],
                            cwd=home, env=env, capture_output=True, text=True, timeout=30)
    elapsed = (time.perf_counter_ns() - start) / 1_000_000
    result.check_returncode()
    if expected is None:
        if not result.stdout.startswith("nib "):
            raise ValueError("unexpected version response")
    elif json.loads(result.stdout)["logs"] != expected:
        raise ValueError("unexpected pure JS result")
    match = re.search(r"^\s*(\d+)\s+maximum resident set size\s*$", result.stderr, re.M)
    if not match:
        raise ValueError("missing macOS peak RSS measurement")
    return elapsed, int(match[1])


def measure(binary, samples, warmups):
    if platform.system() != "Darwin":
        raise ValueError("macOS /usr/bin/time is required")
    binary = binary.resolve(strict=True)
    with binary.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    result = {"binary": str(binary), "sha256": digest,
              "bytes": binary.stat().st_size, "architecture": platform.machine(),
              "macos": platform.mac_ver()[0], "samples": samples, "warmups": warmups,
              "method": "process wall time including spawn and time wrapper; peak RSS in bytes",
              "workloads": {}}
    with tempfile.TemporaryDirectory(prefix="nib-bench-") as directory:
        home = Path(directory)
        for name, (args, expected) in WORKLOADS.items():
            for _ in range(warmups):
                sample(binary, args, expected, home)
            observations = [sample(binary, args, expected, home) for _ in range(samples)]
            elapsed, rss = zip(*observations)
            result["workloads"][name] = {"wall_ms": summary(elapsed), "peak_rss_bytes": summary(rss),
                                          "observations": [{"wall_ms": t, "peak_rss_bytes": m} for t, m in observations]}
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--samples", type=int, default=30)
    parser.add_argument("--warmups", type=int, default=3)
    args = parser.parse_args()
    if args.samples < 1 or args.warmups < 0:
        parser.error("samples must be positive and warmups nonnegative")
    print(json.dumps(measure(args.binary, args.samples, args.warmups), indent=2))


if __name__ == "__main__":
    main()
