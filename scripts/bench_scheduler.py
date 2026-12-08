#!/usr/bin/env python3
"""Aggregate scheduler timestamp JSONL offline. A Rust trace producer is not yet implemented.

The raw schema and aggregation follow pinned nib 0.34.0.
"""
import argparse
import collections
import json
import math
from pathlib import Path

STAGES = {
    "queue": ("enqueued", "dispatch"),
    "spawn_api": ("spawn_begin", "spawn_end"),
    "dispatch_to_worker": ("dispatch", "worker_enter"),
    "dispatch_to_tool": ("dispatch", "tool_begin"),
    "tool": ("tool_begin", "tool_end"),
    "return_to_js": ("tool_end", "received"),
    "return_to_delivery": ("tool_end", "deliver"),
    "join": ("join_begin", "join_end"),
    "record_settle": ("record_begin", "record_end"),
    "bridge": ("bridge_begin", "bridge_end"),
    "resolve_to_js": ("bridge_end", "received"),
}


def summary(values):
    values = sorted(values)
    if not values:
        raise ValueError("empty metric")
    return {
        "n": len(values),
        "p50_us": values[math.ceil(len(values) * 0.50) - 1] / 1000,
        "p95_us": values[math.ceil(len(values) * 0.95) - 1] / 1000,
    }


def aggregate(path, samples):
    metrics = collections.defaultdict(lambda: collections.defaultdict(list))
    groups = collections.defaultdict(lambda: collections.defaultdict(list))
    seen = set()
    calibration = None
    with path.open() as stream:
        for line in stream:
            row = json.loads(line)
            if row["kind"] == "calibration":
                if calibration is not None:
                    raise ValueError("duplicate calibration")
                calibration = {
                    key: summary(row[key])
                    for key in ("clock_pair_ns", "mark_pair_ns", "ack_batch_ns", "loop_batch_ns")
                }
                calibration["ack_batch_calls"] = row["ack_batch_calls"]
                continue
            if not 0 <= row["round"] < samples:
                raise ValueError("unexpected round")
            key = (row["workload"], row["recorded"], row["traced"])
            identity = (*key, row["round"])
            if identity in seen:
                raise ValueError(f"duplicate run {identity}")
            seen.add(identity)
            for name in ("run_ns", "eval_ns", "record_finish_ns"):
                metrics[key][name].append(row[name])
            expected = 16 if row["workload"] == "large" else 128
            if len(row["slots"]) != (expected if row["traced"] else 0):
                raise ValueError("incomplete slots")
            for index, slot in enumerate(row["slots"]):
                kind = "wait" if row["workload"] == "mixed" and index < 4 else "short"
                if row["workload"] == "large":
                    kind = "large"
                call_key = (*key[:2], kind)
                for name, (start, end) in STAGES.items():
                    if name == "record_settle" and not row["recorded"]:
                        continue
                    if slot[start] <= 0 or slot[end] < slot[start]:
                        raise ValueError(f"invalid {name} timestamps")
                    groups[call_key][name].append(slot[end] - slot[start])
    if len(seen) != samples * 16 or calibration is None:
        raise ValueError("missing runs or calibration")
    runs = []
    for (workload, recorded, traced), values in sorted(metrics.items()):
        if len(values["run_ns"]) != samples:
            raise ValueError("missing configuration samples")
        runs.append(dict(workload=workload, recorded=recorded, traced=traced,
                         metrics={k: summary(v) for k, v in values.items()}))
    calls = []
    for (workload, recorded, kind), values in sorted(groups.items()):
        calls.append(dict(workload=workload, recorded=recorded, kind=kind,
                          metrics={k: summary(v) for k, v in values.items()}))
    return dict(calibration=calibration, runs=runs, calls=calls)



def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("raw", type=Path)
    parser.add_argument("--samples", type=int, required=True)
    args = parser.parse_args()
    if args.samples < 1:
        parser.error("samples must be positive")
    print(json.dumps(aggregate(args.raw, args.samples), indent=2))


if __name__ == "__main__":
    main()
