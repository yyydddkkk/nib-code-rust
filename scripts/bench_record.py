#!/usr/bin/env python3
"""Time paired Rust nib ask Sessions against a loopback mock (JSONL output).

Usage: python3 scripts/bench_record.py [--smoke] BEFORE AFTER
Includes process startup, mock round trips and Session persistence. Smoke is
a correctness check, not evidence of matched builds or release performance.
"""
import argparse
import hashlib
import json
from pathlib import Path
import re
import statistics
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests"))
import test_loop

MIB = 1024 * 1024
WORKLOADS = ((128, 64), (MIB, 8))


def fixture(index, size):
    return chr(65 + index % 26) * size


def expected_calls(size, calls):
    """Independent byte oracle, including hashes of *unclipped* read results."""
    rows = []
    seen = set()
    for i in range(calls):
        result = json.dumps(dict(next_offset=None, text=fixture(i, size)), separators=(",", ":"))
        digest = hashlib.sha256(result.encode()).hexdigest()
        rows.append(dict(step=1, run=0, index=i, seq=i, name="read",
                         args={"path": f"fixture-{i}"}, ok=True,
                         result={"same_as": digest} if digest in seen else result[:MIB],
                         sha256=digest, truncated=len(result) > MIB))
        seen.add(digest)
    return rows


def jsonl(path):
    with path.open(encoding="utf-8") as stream:
        return [json.loads(line) for line in stream]


def canonical(row):
    # Python dict equality alone equates JSON true with 1 and false with 0.
    return json.dumps(row, sort_keys=True, allow_nan=False)


def validate_recording(path, run, expected, enabled):
    sidecars = list(path.parent.glob("*.calls.jsonl"))
    if not enabled:
        if sidecars or "rust_recording_id" in run:
            raise ValueError("recording present with NIB_RECORD=off")
        return
    if sidecars != [path]:
        raise ValueError("missing or unexpected Session sidecar")
    rows = jsonl(path)
    if len(rows) != len(expected) + 1:
        raise ValueError("wrong sidecar row count")
    footer = rows.pop()
    for i, (actual, wanted) in enumerate(zip(rows, expected)):
        if canonical(actual) != canonical(wanted):
            raise ValueError(f"noncanonical read row {i}")
    # The random id must match the committed Run, not another sample.
    identity = run.get("rust_recording_id", "")
    if not re.fullmatch("[0-9a-f]{32}", identity):
        raise ValueError("invalid Run recording identity")
    start = footer["meta"].pop("start_ms_epoch", None)
    if type(start) is not int or start <= 0:
        raise ValueError("invalid recording start time")
    # A 1 MiB file plus the read JSON envelope exceeds the literal cap.
    # Incomplete here means clipped capture, not a failed or missing read.
    meta = dict(end="ok", incomplete=any(row["truncated"] for row in expected),
                output_policy=3, run_output_bytes=32768, rust_background_tools=True,
                rust_llm_tools=True, rust_view_tools=True, rust_recording_id=identity)
    if canonical(footer) != canonical(dict(step=1, run=0, meta=meta)):
        raise ValueError("noncanonical recording footer or mismatched identity")


def validate_session(directory, stdout, expected, enabled):
    events = [json.loads(line) for line in stdout.splitlines()]
    sid = events[0]["start"]["session_id"]
    if not re.fullmatch("[0-9a-f]{32}", sid):
        raise ValueError("invalid Session id")
    path = directory / f"{sid}.jsonl"
    rows = jsonl(path)
    run, = [r for row in rows for r in row.get("run_results", [])]
    messages = [m for row in rows for m in row.get("messages", [])]
    tool, = [m for m in messages if m["role"] == "tool"]
    event, = [e["run_end"] for e in events if "run_end" in e]
    end = events[-1]["end"]
    if (run["ok"] is not True or tool["run_ok"] is not True or event["ok"] is not True
            or run["tool_call_id"] != tool["tool_call_id"] or end["steps"] != 2
            or event["output"] != "complete" or tool["content"] != event["output"]
            or end["text"] != "done" or messages[-1]["role"] != "assistant"
            or messages[-1]["content"] != end["text"]):
        raise ValueError("unexpected Run or Session output")
    if run["tool_summary"]["counts"] != [dict(name="read", count=len(expected))]:
        raise ValueError("wrong number of host reads")
    validate_recording(path.with_suffix(".calls.jsonl"), run, expected, enabled)


def sample(case, binary, code, expected, enabled):
    with tempfile.TemporaryDirectory(dir=case.tmp) as home:
        env = {key: case.env[key] for key in
               ("NIB_BASE_URL", "NIB_MODEL", "NIB_API_KEY", "NO_PROXY")}
        env.update(HOME=home, USERPROFILE=home, NIB_HOME=str(Path(home) / "nib"),
                   CODEX_HOME=str(Path(home) / "codex"), NIB_PROVIDER="chat_completions",
                   NIB_RECORD="on" if enabled else "off")
        case.requests.clear()
        case.replies.extend([test_loop.run_call(code), test_loop.answer("done")])
        start = time.perf_counter_ns()
        result = subprocess.run([binary, "ask", "--json", "Read fixtures"], cwd=case.cwd,
                                env=env, capture_output=True, text=True, timeout=30)
        elapsed = (time.perf_counter_ns() - start) / 1e6
        if result.returncode:
            raise RuntimeError(result.stdout + result.stderr)
        if len(case.requests) != 2 or case.replies:
            raise ValueError("unexpected mock exchange")
        delivered = case.requests[-1][2]["messages"][-1]
        if delivered["role"] != "tool" or delivered["content"] != "complete":
            raise ValueError("unexpected tool output delivered to mock")
        validate_session(Path(env["NIB_HOME"]) / "sessions", result.stdout, expected, enabled)
        return elapsed


def measure(binaries, smoke=False):
    case = test_loop.LoopTest()
    case.setUp()
    results = []
    try:
        for size, calls in WORKLOADS:
            for i in range(calls):
                (case.cwd / f"fixture-{i}").write_text(fixture(i, size))
            expected = expected_calls(size, calls)
            code = (
                f"for(let i=0;i<{calls};i++) {{"
                "const r=await tools.read({path:'fixture-'+i});"
                f"if(r.text.length!=={size} || r.next_offset!==null) throw Error('short result');"
                "} console.log('complete');"
            )
            for enabled in (True, False):
                samples = [[], []]
                for trial in range(2 if smoke else 8):
                    for index in ((1, 0) if trial % 2 else (0, 1)):
                        ms = sample(case, binaries[index], code, expected, enabled)
                        if trial:
                            samples[index].append(ms)
                for label, binary, values in zip(("before", "after"), binaries, samples):
                    results.append(dict(label=label, binary=str(binary), size=size, calls=calls,
                                        enabled=enabled, smoke=smoke, samples_ms=values,
                                        median_ms=statistics.median(values)))
    finally:
        case.tearDown()
        case.doCleanups()
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    parser.add_argument("--smoke", action="store_true", help="one warmup and one measured pair")
    args = parser.parse_args()
    # Never publish partial results if any workload fails validation.
    for row in measure((args.before.resolve(), args.after.resolve()), args.smoke):
        print(json.dumps(row))


if __name__ == "__main__":
    main()
