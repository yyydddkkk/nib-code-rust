#!/usr/bin/env python3
"""Offline checks for the paired Session recorder benchmark."""
import copy
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import bench_record as bench


class BenchmarkTests(unittest.TestCase):
    def test_smoke_real_sessions(self):
        binary = ROOT / "target/debug/nib"
        result = subprocess.run(
            [sys.executable, bench.__file__, "--smoke", binary, binary],
            capture_output=True, text=True, timeout=90,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        rows = [json.loads(line) for line in result.stdout.splitlines()]
        self.assertCountEqual(
            [(r["label"], r["size"], r["calls"], r["enabled"]) for r in rows],
            [(label, size, calls, enabled) for label in ("before", "after")
             for size, calls in [(128, 64), (1048576, 8)] for enabled in (True, False)],
        )
        for row in rows:
            self.assertTrue(row["smoke"])
            self.assertGreater(row["median_ms"], 0)
            self.assertEqual(row["samples_ms"], [row["median_ms"]])

    def test_full_schedule_excludes_warmup_and_keeps_pair_labels(self):
        with mock.patch.object(bench, "sample", side_effect=range(64)) as sample:
            rows = bench.measure(("A", "B"))
        self.assertEqual([call.args[1] for call in sample.call_args_list],
                         ["A", "B", "B", "A"] * 16)
        self.assertEqual([call.args[4] for call in sample.call_args_list],
                         ([True] * 16 + [False] * 16) * 2)
        self.assertEqual(len(rows), 8)
        for i, row in enumerate(rows):
            offsets = [3, 4, 7, 8, 11, 12, 15] if i % 2 == 0 else [2, 5, 6, 9, 10, 13, 14]
            self.assertEqual(row["samples_ms"], [i // 2 * 16 + n for n in offsets])
            self.assertEqual(row["median_ms"], row["samples_ms"][3])

    def test_late_failure_does_not_publish_partial_results(self):
        with mock.patch.object(bench, "sample", side_effect=[1] * 15 + [ValueError("bad")]), \
                mock.patch.object(sys, "argv", ["bench_record", "--smoke", "A", "B"]), \
                mock.patch("builtins.print") as output:
            with self.assertRaisesRegex(ValueError, "bad"):
                bench.main()
            output.assert_not_called()


class ValidationTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.directory = Path(tmp.name)
        self.path = self.directory / ("a" * 32 + ".calls.jsonl")
        self.identity = "b" * 32
        self.run = dict(ok=True, tool_call_id="run-1", rust_recording_id=self.identity,
                        tool_summary=dict(counts=[dict(name="read", count=27)]))
        self.expected = bench.expected_calls(128, 27)
        self.footer = dict(step=1, run=0, meta=dict(
            start_ms_epoch=123, end="ok", incomplete=False, output_policy=3,
            run_output_bytes=32768, rust_background_tools=True, rust_llm_tools=True, rust_view_tools=True,
            rust_recording_id=self.identity))

    def validate(self, rows):
        self.path.write_text("".join(json.dumps(row) + "\n" for row in rows))
        bench.validate_recording(self.path, self.run, self.expected, True)

    def test_rejects_drift_even_when_row_count_matches(self):
        good = self.expected + [self.footer]
        self.validate(good)
        for index, key, value in [
            (0, "step", 2), (1, "run", 1), (2, "index", 1), (0, "seq", 2),
            (0, "args", {"path": "wrong"}), (0, "ok", False), (0, "sha256", "f" * 64),
            (0, "result", "wrong"), (26, "result", {"same_as": "0" * 64}),
            (0, "ok", 1), (0, "index", False), (1, "truncated", True), (-1, "end", "error"), (-1, "incomplete", True),
            (-1, "rust_recording_id", "c" * 32), (-1, "start_ms_epoch", None),
            (-1, "output_policy", 2), (-1, "extra", True),
        ]:
            with self.subTest(index=index, key=key):
                rows = copy.deepcopy(good)
                row = rows[index] if index >= 0 else rows[index]["meta"]
                row[key] = value
                with self.assertRaises(ValueError):
                    self.validate(rows)
        for rows in (good[:-1], good + [self.footer]):
            with self.assertRaises(ValueError):
                self.validate(rows)

    def test_missing_on_or_even_empty_off_sidecar(self):
        with self.assertRaises(ValueError):
            bench.validate_recording(self.path, self.run, self.expected, True)
        self.path.touch()
        with self.assertRaises(ValueError):
            bench.validate_recording(self.path, {}, self.expected, False)

    def test_final_mock_answer_cannot_mask_failed_or_different_tool_output(self):
        self.validate(self.expected + [self.footer])
        stdout = "\n".join(map(json.dumps, [
            dict(start=dict(session_id="a" * 32)), dict(run_end=dict(ok=True, output="complete")),
            dict(end=dict(steps=2, text="done"))]))
        for ok, content in [(True, "incomplete"), (False, "complete")]:
            tool = dict(role="tool", run_ok=ok, content=content, tool_call_id="run-1")
            log = dict(run_results=[self.run], messages=[tool, dict(role="assistant", content="done")])
            (self.directory / ("a" * 32 + ".jsonl")).write_text(json.dumps(log) + "\n")
            with self.assertRaisesRegex(ValueError, "output"):
                bench.validate_session(self.directory, stdout, self.expected, True)


if __name__ == "__main__":
    unittest.main()
