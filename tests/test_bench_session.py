"""Offline black-box and failure-path checks for the Rust Session benchmark."""
import copy
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import bench_session as bench

BINARY = Path(os.environ.get("NIB_TEST_BIN", ROOT / "target/debug/nib")).resolve()


class SessionBenchmark(unittest.TestCase):
    def test_smoke_real_cli(self):
        with tempfile.TemporaryDirectory() as tmp:
            # If inherited, this invalid configuration would break the trial.
            env = dict(os.environ, HOME=tmp, NIB_HOME=tmp, NIB_PROVIDER="invalid",
                       NIB_BASE_URL="http://127.0.0.1:1", NIB_API_KEY="not-used")
            result = subprocess.run(
                [sys.executable, bench.__file__, "--binary", BINARY, "--smoke"],
                cwd=tmp, env=env, text=True, capture_output=True, timeout=90)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(list(Path(tmp).iterdir()), [])
        report = json.loads(result.stdout)
        self.assertTrue(report["smoke"])
        self.assertEqual(report["artifact"]["sha256"], hashlib.sha256(BINARY.read_bytes()).hexdigest())
        self.assertEqual(report["artifact"]["bytes"], BINARY.stat().st_size)
        self.assertEqual((report["session_turns"], report["resume_turns"]), (2, 1))
        trial, = report["trials"]
        self.assertRegex(trial["session_id"], "^[a-f0-9]{32}$")
        self.assertEqual((trial["requests"], trial["reads"]), (6, 3))
        self.assertGreater(trial["log_bytes_after"], trial["log_bytes_before"])
        self.assertEqual(trial["usage"]["prompt_tokens"], 13500)
        self.assertEqual(trial["usage"]["completion_tokens"], 45)
        self.assertEqual(trial["resume"]["usage"]["completion_tokens"], 15)
        for phase in ("session", "resume"):
            self.assertGreater(trial[phase]["wall_ms"], 0)
            self.assertEqual(trial[phase]["wall_ms"], report["medians"][phase]["wall_ms"])
            if bench.RSS_SCALE:
                self.assertGreater(trial[phase]["peak_rss_bytes"], 0)
            else:
                self.assertIsNone(trial[phase]["peak_rss_bytes"])

    def test_reject_corrupted_evidence(self):
        with (mock.patch.object(bench, "validate_log", wraps=bench.validate_log) as log,
              mock.patch.object(bench, "validate_resume", wraps=bench.validate_resume) as resume):
            bench.trial(BINARY, 2)
        data, requests, turns = log.call_args.args
        missing = copy.deepcopy(requests)
        del missing[-2]["messages"][1:5]
        with self.assertRaisesRegex(ValueError, "wire history"):
            bench.validate_log(data, missing, turns)
        with self.assertRaisesRegex(ValueError, "count"):
            bench.validate_log(data, requests[:-1], turns)
        with self.assertRaisesRegex(ValueError, "unterminated"):
            bench.validate_log(data[:-1], requests, turns)
        for key, error in (("usage", "usage"), ("calls", "host read"), ("messages", "logged messages")):
            rows = list(map(json.loads, data.splitlines()))
            if key == "usage":
                rows[-1][key]["prompt_tokens"] += 1
            elif key == "calls":
                rows[-2][key][0]["ok"] = False
            else:
                rows[-1][key][0]["content"] = "wrong"
            tampered = "".join(json.dumps(row) + "\n" for row in rows).encode()
            with self.assertRaisesRegex(ValueError, error):
                bench.validate_log(tampered, requests, turns)
        out, sid, i = resume.call_args.args
        with self.assertRaisesRegex(ValueError, "identity"):
            bench.validate_resume(out, "different", i)
        events = list(map(json.loads, out.splitlines()))
        events[-1]["end"]["usage"]["completion_tokens"] = 0
        with self.assertRaisesRegex(ValueError, "resume usage"):
            bench.validate_resume("\n".join(map(json.dumps, events)), sid, i)

    def test_no_report_after_late_failure(self):
        with (mock.patch.object(sys, "argv", ["bench", "--binary", str(BINARY)]),
              mock.patch.object(bench, "trial", side_effect=[{}, ValueError("bad history")]),
              mock.patch("builtins.print") as output):
            with self.assertRaisesRegex(ValueError, "bad history"):
                bench.main()
            output.assert_not_called()

    def test_full_schedule_and_unsupported_rss(self):
        phases = [dict(wall_ms=x, peak_rss_bytes=None) for x in (6, 3, 1, 9, 4)]
        rows = [dict(session=p, resume=p) for p in phases]
        with (mock.patch.object(bench, "trial", side_effect=rows) as trial,
              mock.patch.object(bench, "RSS_SCALE", None)):
            report = bench.measure(BINARY, False)
        self.assertEqual(trial.call_args_list, [mock.call(BINARY, 32)] * 5)
        self.assertEqual(report["trials"], rows)
        self.assertEqual(report["medians"]["session"], {"wall_ms": 4})
        self.assertEqual(report["rss"], "unavailable")

    def test_timeout_reaps_child(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(bench, "TIMEOUT", 0.1):
            cwd = Path(tmp) / "work"
            cwd.mkdir()
            with self.assertRaises(subprocess.TimeoutExpired):
                bench.invoke(sys.executable, ["-I", "-S", "-c", "import time; time.sleep(10)"],
                             {"HOME": tmp}, cwd)


if __name__ == "__main__":
    unittest.main()
