import contextlib
import importlib.util
import io
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("migrate", ROOT / "scripts/migrate.py")
migrate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(migrate)


class MigrationTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        (self.root / "migration").mkdir()
        self.plan = {"baseline": {"version": "test", "commit": "abc", "repository": "reference"}, "tasks": [
            {"id": "one", "title": "First", "source": ["src/*"], "reference_tests": ["test_first.py"], "scope": "first", "gate": "tests/one.py"},
            {"id": "two", "title": "Second", "source": [], "reference_tests": [], "scope": "second", "gate": "tests/two.py"},
        ]}
        self.progress = {"baseline": "abc", "accepted": {}}
        self.write()

    def write(self):
        for name, value in [("plan", self.plan), ("progress", self.progress)]:
            (self.root / f"migration/{name}.json").write_text(json.dumps(value))

    def test_inventory_and_prompt(self):
        m = migrate.Migration(self.root)
        with patch.object(m, "git", return_value=["src/main.zig", "tests/test_first.py"]):
            self.assertEqual(m.inventory(), (1, 1))
        self.assertIn("Pinned reference commit: abc", m.prompt(m.current()))
        with patch.object(m, "git", return_value=["src/main.zig", "third_party/extra.zig", "tests/test_first.py"]):
            with self.assertRaisesRegex(ValueError, "unmapped source"):
                m.inventory()

    def test_missing_gate_blocks_progress(self):
        m = migrate.Migration(self.root)
        with patch.object(m, "inventory", return_value=(1, 1)), patch.object(m, "command") as command:
            with self.assertRaisesRegex(ValueError, "missing parity gate"):
                m.accept(m.current(), "review")
            command.assert_not_called()
        self.assertEqual(migrate.Migration(self.root).accepted, {})

    def test_failure_does_not_advance(self):
        m = migrate.Migration(self.root)
        with patch.object(m, "check", side_effect=subprocess.CalledProcessError(1, "test")):
            with self.assertRaises(subprocess.CalledProcessError):
                m.accept(m.current(), "review")
        self.assertEqual(migrate.Migration(self.root).current()["id"], "one")

    def test_review_required_and_advances_one(self):
        m = migrate.Migration(self.root)
        with patch.object(m, "check") as check, contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaises(ValueError):
                m.accept(m.current(), " ")
            m.accept(m.current(), "matched fixtures")
            check.assert_called_once()
        updated = migrate.Migration(self.root)
        self.assertEqual(updated.current()["id"], "two")
        self.assertEqual(updated.accepted["one"]["review"], "matched fixtures")

    def test_future_task_cannot_be_accepted(self):
        self.progress["accepted"] = {"two": {}}
        self.write()
        with self.assertRaisesRegex(ValueError, "ordered prefix"):
            migrate.Migration(self.root)

    def test_actual_baseline_inventory(self):
        sources, tests = migrate.Migration(ROOT).inventory()
        self.assertGreater(sources, 100)
        self.assertGreater(tests, 30)


if __name__ == "__main__":
    unittest.main()
