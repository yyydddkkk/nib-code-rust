"""Offline REL-21 fixtures; never run the listed gates or open a real checkout."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

SCRIPTS = Path(__file__).resolve().parents[1] / "scripts"
sys.path.insert(0, str(SCRIPTS))
import parity_readiness as readiness


class ReadinessTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.files = {"src/a.zig", "tests/test_a.py", "scripts/build.py"}
        self.gate = "tests/parity/test_a.py"
        self.plan = {
            "baseline": {"commit": readiness.PIN},
            "tasks": [{"id": "a", "source": ["src/*.zig"], "gate": self.gate,
                       "reference_tests": ["test_a.py"]}],
            "artifacts": [{"owner": "a", "patterns": ["scripts/*"]}],
        }
        self.case = {"id": "example", "owner": "a", "due": "a", "reference": "tests/test_a.py",
                     "tests": [{"path": self.gate, "symbol": "test_ok"},
                               {"path": "src/tests.rs", "symbol": "unit"}]}
        self.ledger = {"baseline": readiness.PIN, "cases": [self.case]}
        self.progress = {"baseline": readiness.PIN,
                         "accepted": {"a": {"review": "passed", "accepted_at": "2026-01-01"}}}
        self.write(self.gate, 'raise RuntimeError("never import")\n'
                   '@unittest.skipUnless(native, "native only")\ndef test_ok(): pass\n')
        self.write("src/tests.rs", "#[ignore]\nfn unit() { xs.skip(1); }\n")

    def write(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    def save(self):
        for name, obj in [("plan", self.plan), ("cases", self.ledger), ("progress", self.progress)]:
            self.write(f"migration/{name}.json", json.dumps(obj))

    def report(self):
        self.save()
        return readiness.inventory(self.root, self.files)

    def test_all_links_resolve_and_accepted_still_not_ready(self):
        report = self.report()
        self.assertFalse(report["ready"])
        self.assertEqual(report["issues"], [])
        self.assertEqual(report["unresolved"], {})
        self.assertEqual(report["assignments"]["source"], {"src/a.zig": ["a"]})
        self.assertEqual(report["assignments"]["tests"], {"tests/test_a.py": ["a"]})
        self.assertEqual(report["assignments"]["artifacts"], {"scripts/build.py": ["a"]})
        self.assertEqual(len(report["skip_sites"]), 2)
        for key in ("execution", "linux", "macos", "windows", "benchmarks", "decision", "REL-20"):
            self.assertIn(key, report["missing_proof"])
        text = "\n".join(readiness.render(report))
        self.assertIn("native only", text)
        self.assertIn("actual skips and failures unknown", text)

    def test_all_mapping_gaps_and_dispositions_survive(self):
        self.progress["accepted"] = {}
        self.case["disposition"] = "safety-restricted-scope"
        self.ledger["cases"].append(dict(self.case, id="empty", tests=[],
                                         disposition="maintainer-approved-safety-divergence"))
        (self.root / self.gate).unlink()
        self.write("src/tests.rs", "// fn unit() {}\nfn unit_extra() {}")
        report = self.report()
        self.assertEqual(report["unresolved"]["empty"], ["no tests"])
        self.assertEqual(report["unresolved"]["example"], [
            "missing file: " + self.gate, "definition not located: src/tests.rs:unit"])
        self.assertEqual(report["slices"][0]["unresolved"], 2)
        self.assertFalse(report["slices"][0]["gate_present"])
        self.assertIn("not accepted: a", report["issues"])
        self.assertEqual(report["dispositions"], {"safety-restricted-scope": 1,
                                                  "maintainer-approved-safety-divergence": 1})

    def test_stale_conflicting_and_unassigned_paths(self):
        self.files.update({"build.zig", "tests/test_other.py", "install.sh"})
        self.plan["tasks"].append({"id": "b", "gate": "tests/test_b.py",
                                   "source": ["src/a.zig", "gone"], "reference_tests": ["test_a.py"]})
        self.case["reference"] = "tests/missing.py"
        report = self.report()
        issues = "\n".join(report["issues"])
        for substring in ("stale source", "build.zig", "install.sh", "missing pinned reference",
                          "no direct case reference: tests/test_other.py"):
            self.assertIn(substring, issues)
        for kind in ("source", "tests"):
            self.assertIn(["a", "b"], report["assignments"][kind].values())

    def test_malformed_ledgers_fail_closed(self):
        for obj, key, value in [(self.progress, "baseline", "HEAD"),
                                (self.progress, "accepted", {"unknown": {}}),
                                (self.case, "due", "missing"),
                                (self.ledger, "cases", [self.case, self.case]),
                                (self.plan["tasks"][0], "gate", "../outside.py"),
                                (self.case["tests"][0], "path", "/outside.py")]:
            with self.subTest(key=key, value=value):
                with patch.dict(obj, {key: value}), self.assertRaises(ValueError):
                    self.report()

    def test_symlinked_parent_rejected(self):
        target = self.root / "src"
        target.rename(self.root / "other")
        try:
            target.symlink_to(self.root / "other", target_is_directory=True)
        except OSError as error:
            self.skipTest(str(error))
        with self.assertRaisesRegex(ValueError, "symlink"):
            self.report()

    def test_reference_uses_pinned_object_not_worktree(self):
        (self.root / ".git").mkdir()
        with patch.object(subprocess, "check_output", return_value=b"src/a.zig\0") as git:
            self.assertEqual(readiness.pinned_files(self.root), {"src/a.zig"})
        self.assertEqual(git.call_args.args[0][-1], readiness.PIN)
        self.assertEqual(git.call_args.kwargs["env"]["GIT_NO_LAZY_FETCH"], "1")

    def test_cli_unavailable_tree_read_only_and_bad_input(self):
        self.save()
        command = [sys.executable, "-B", str(SCRIPTS / "parity_readiness.py"),
                   "--root", str(self.root), "--reference", str(self.root / "missing")]

        def snapshot():
            return {p: p.read_bytes() for p in self.root.rglob("*") if p.is_file()}

        before = snapshot()
        for args in ([], ["--json"]):
            result = subprocess.run(command + args, capture_output=True, text=True)
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertIn("NOT READY", result.stdout)
            self.assertIn("pinned tree unavailable", result.stdout)
            if args:
                report = json.loads(result.stdout)
                self.assertIsNone(report["assignments"])
                self.assertFalse(report["ready"])
        self.assertEqual(before, snapshot())
        self.write("migration/progress.json", '{"accepted": {}, "accepted": {}}')
        result = subprocess.run(command + ["--json"], capture_output=True, text=True)
        self.assertEqual(result.returncode, 2)
        self.assertIn("duplicate JSON key", json.loads(result.stdout)["error"])


if __name__ == "__main__":
    unittest.main()
