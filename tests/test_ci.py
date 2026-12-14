"""Offline checks for Rust parity planning and execution (stdlib only)."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.dont_write_bytecode = True
sys.path.insert(0, str(ROOT / "scripts"))
import ci_matrix as ci


def invoke(script, cwd, *args):
    return subprocess.run(
        [sys.executable, "-B", ROOT / "scripts" / script, *args],
        cwd=cwd, capture_output=True, text=True, timeout=15,
        env={"PATH": os.environ["PATH"], "HOME": str(cwd), "NIB_TEST_BIN": "ignored",
             "NIB_TEST_SENTINEL": "not for children"},
    )


class Planning(unittest.TestCase):
    def test_discovery_only_runnable_parity_paths(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            parity = root / "tests/parity"
            parity.mkdir(parents=True)
            (root / "tests/test_ci.py").touch()
            (parity / "tui_screen.py").touch()
            with self.assertRaisesRegex(ValueError, "No parity"):
                ci.discover_tests(root)
            for name in ("test_z.py", "test_a.py"):
                (parity / name).touch()
            self.assertEqual(ci.discover_tests(root),
                             ["tests/parity/test_a.py", "tests/parity/test_z.py"])
            (parity / "test_bad name.py").touch()
            with self.assertRaisesRegex(ValueError, "Invalid parity"):
                ci.discover_tests(root)

    def test_longest_first_ties_and_default(self):
        seconds = {"a": 8, "b": 7, "c": 6, "d": 5}
        self.assertEqual(ci.balanced_groups(list(seconds), seconds, 2),
                         [["a", "d"], ["b", "c"]])
        self.assertEqual(ci.balanced_groups(["c", "b", "a"], {}, 2), [["a", "c"], ["b"]])
        self.assertEqual(ci.DEFAULT_SECONDS, 10)
        self.assertEqual(ci.balanced_groups(["new", "fast", "slow"], {"fast": 1, "slow": 20}, 2),
                         [["slow"], ["new", "fast"]])
        self.assertEqual(ci.balanced_groups(["a"], {}), [["a"]])
        self.assertEqual(ci.balanced_groups([], {}), [])

    def test_reject_invalid_inputs(self):
        for seconds in ([], {"a": 0}, {"a": -1}, {"a": float("nan")},
                        {"a": float("inf")}, {"a": True}, {"a": "1"}):
            with self.subTest(seconds=seconds), self.assertRaises(ValueError):
                ci.balanced_groups(["a"], seconds)
        with self.assertRaisesRegex(ValueError, "positive"):
            ci.balanced_groups(["a"], {}, 0)
        with self.assertRaisesRegex(ValueError, "Duplicate"):
            ci.balanced_groups(["a", "a"], {})

    def test_exact_repository_coverage_and_stability(self):
        tests = sorted(p.relative_to(ROOT).as_posix() for p in ROOT.glob("tests/parity/test_*.py"))
        self.assertIn("tests/parity/test_tui.py", tests)
        self.assertEqual(ci.discover_tests(ROOT), tests)
        self.assertLessEqual(set(ci.SECONDS), set(tests))
        plans = ci.matrices(tests, ci.SECONDS)
        self.assertEqual(plans, ci.matrices(tests[::-1], dict(reversed(list(ci.SECONDS.items())))))
        for platform, count in (("linux", 6), ("macos", 3)):
            entries = plans[platform]["include"]
            self.assertEqual([e["name"] for e in entries], [f"group-{i}" for i in range(count)])
            groups = [e["test"].split() for e in entries]
            self.assertTrue(all(groups))
            self.assertCountEqual([t for g in groups for t in g], tests)

    def test_estimated_peak_beats_round_robin(self):
        tests = ci.discover_tests(ROOT)

        def peak(groups):
            return max(sum(ci.SECONDS.get(t, ci.DEFAULT_SECONDS) for t in g) for g in groups)

        for count in (ci.LINUX_SHARDS, ci.MACOS_GROUPS):
            self.assertLess(peak(ci.balanced_groups(tests, ci.SECONDS, count)),
                            peak([tests[i::count] for i in range(count)]))

    def test_cli_outside_repository_and_custom_timings(self):
        with tempfile.TemporaryDirectory() as tmp:
            tests = ci.discover_tests(ROOT)
            result = invoke("ci_matrix.py", tmp)
            self.assertEqual(result.returncode, 0, result)
            self.assertEqual(result.stdout, invoke("ci_matrix.py", tmp).stdout)
            plans = {k: json.loads(v) for k, v in
                     (line.split("=", 1) for line in result.stdout.splitlines())}
            self.assertEqual(plans, ci.matrices(tests, ci.SECONDS))
            seconds = {tests[-1]: 123.5}
            (Path(tmp) / "times.json").write_text(json.dumps(seconds))
            custom = invoke("ci_matrix.py", tmp, "--platform", "macos", "--seconds", "times.json")
            self.assertEqual(custom.returncode, 0, custom)
            self.assertEqual(json.loads(custom.stdout), ci.matrices(tests, seconds)["macos"])


class Execution(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.parity = self.root / "tests/parity"
        self.parity.mkdir(parents=True)

    def execute(self, plan, *args):
        return invoke("ci_e2e_groups.py", self.root, json.dumps(plan), *args)

    def test_parallel_groups_continue_and_report_failure(self):
        (self.parity / "test_wait.py").write_text(
            "from pathlib import Path\nimport time\n"
            "Path('waiting').touch()\n"
            "deadline = time.monotonic() + 5\n"
            "while not Path('signal').exists() and time.monotonic() < deadline:\n"
            "    time.sleep(.01)\n"
            "assert Path('signal').exists()\n"
            "print('intentional failure')\nraise SystemExit(7)\n")
        (self.parity / "test_signal.py").write_text(
            "from pathlib import Path\nimport time\n"
            "deadline = time.monotonic() + 5\n"
            "while not Path('waiting').exists() and time.monotonic() < deadline:\n"
            "    time.sleep(.01)\n"
            "assert Path('waiting').exists()\nPath('signal').touch()\n")
        (self.parity / "test_after.py").write_text("print('continued')\n")
        plan = {"include": [{"test": "tests/parity/test_wait.py tests/parity/test_after.py"},
                            {"test": "tests/parity/test_signal.py"}]}
        result = self.execute(plan)
        self.assertEqual(result.returncode, 1, result)
        self.assertIn("FAIL: tests/parity/test_wait.py (exit 7)", result.stdout)
        self.assertIn("intentional failure", result.stdout)
        self.assertIn("3 scripts, 1 failed (2 groups)", result.stdout)
        self.assertEqual((self.root / "e2e-logs/test_after.py.log").read_text(), "continued\n")

    def test_generated_plan_and_selected_shard_use_isolated_fixtures(self):
        for name in ("test_cli_release.py", "test_other.py"):
            (self.parity / name).write_text(
                "from pathlib import Path\nimport os\n"
                "assert 'NIB_TEST_SENTINEL' not in os.environ\n"
                "assert Path.home() != Path.cwd()\n"
                "print(Path(os.environ['NIB_TEST_BIN']).parent.name)\n")
        plan = ci.matrices(ci.discover_tests(self.root), {})["linux"]
        result = self.execute(plan, "--group", "group-0")
        self.assertEqual(result.returncode, 0, result)
        logs = self.root / "e2e-logs"
        self.assertEqual((logs / "test_cli_release.py.log").read_text(), "release\n")
        self.assertFalse((logs / "test_other.py.log").exists())
        result = self.execute(plan)
        self.assertEqual(result.returncode, 0, result)
        self.assertEqual((logs / "test_other.py.log").read_text(), "debug\n")

    def test_reject_bad_plans_before_running_anything(self):
        test = "tests/parity/test_valid.py"
        (self.root / test).touch()
        for groups in ([], [""], [test, test], [test] * 7, ["tests/test_ci.py"],
                       [test, "tests/parity/../test_ci.py"], ["tests/parity/test_missing.py"]):
            with self.subTest(groups=groups):
                result = self.execute({"include": [{"test": group} for group in groups]})
                self.assertEqual(result.returncode, 2, result)
        (self.parity / "test_new.py").touch()
        self.assertEqual(self.execute({"include": [{"test": test}]}).returncode, 2)
        self.assertFalse((self.root / "e2e-logs").exists())


if __name__ == "__main__":
    unittest.main(verbosity=2)
