import contextlib
import importlib.util
import io
import json
import os
import sys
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
        self.root = Path(self.tmp.name).resolve()
        (self.root / "migration").mkdir()
        self.plan = {"baseline": {"version": "test", "commit": "abc", "repository": "reference"}, "tasks": [
            {"id": "one", "title": "First", "source": ["src/*"], "reference_tests": ["test_first.py"], "scope": "first", "gate": "tests/one.py"},
            {"id": "two", "title": "Second", "source": [], "reference_tests": [], "scope": "second", "gate": "tests/two.py"},
        ]}
        self.progress = {"baseline": "abc", "accepted": {}}
        self.cases = {"baseline": "abc", "cases": []}
        self.files = ["src/main.zig", "tests/test_first.py"]
        self.write()

    def write(self):
        for name, value in [("plan", self.plan), ("progress", self.progress), ("cases", self.cases)]:
            (self.root / f"migration/{name}.json").write_text(json.dumps(value))

    def migration(self):
        self.write()
        m = migrate.Migration(self.root)
        git = patch.object(m, "git", return_value=self.files)
        git.start()
        self.addCleanup(git.stop)
        return m

    def file(self, path, text=""):
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text)
        return target

    def case(self, **changes):
        case = dict(id="first-case", reference="tests/test_first.py", owner="one",
                    due="one", tests=[])
        case.update(changes)
        self.cases["cases"].append(case)
        return case

    def assert_blocked(self, m, message):
        before = (self.root / "migration/progress.json").read_bytes()
        with patch.object(m, "command") as command:
            with self.assertRaisesRegex(ValueError, message):
                m.accept(m.current(), "review")
            command.assert_not_called()
        self.assertEqual((self.root / "migration/progress.json").read_bytes(), before)

    def test_linked_worktree_resolves_reference_from_primary_checkout(self):
        self.file(".git", "gitdir: /unused/worktrees/linked\n")
        primary = self.root / "primary"
        with patch.object(subprocess, "check_output", return_value=str(primary / ".git") + "\n") as git:
            m = migrate.Migration(self.root)
            self.assertEqual(m.reference, (primary / "reference").resolve())
            git.assert_called_once()
        (self.root / "reference").mkdir()
        with patch.object(subprocess, "check_output") as git:
            self.assertEqual(migrate.Migration(self.root).reference, (self.root / "reference").resolve())
            git.assert_not_called()

    def test_renamed_reference_checkout(self):
        self.plan["baseline"]["repository"] = "../nib-code"
        checkout = self.root / "rust"
        self.root = checkout
        (checkout / "migration").mkdir(parents=True)
        self.write()
        alternate = checkout.parent / "nibcode"
        alternate.mkdir()
        self.assertEqual(migrate.Migration(checkout).reference, alternate)
        configured = checkout.parent / "nib-code"
        configured.mkdir()
        self.assertEqual(migrate.Migration(checkout).reference, configured)
        configured.rmdir()
        linked = checkout.parent / "worktrees" / "linked"
        linked.mkdir(parents=True)
        self.root = linked
        (linked / "migration").mkdir()
        self.write()
        self.file(".git", "gitdir: /unused/worktrees/linked\n")
        with patch.object(subprocess, "check_output", return_value=str(checkout / ".git") + "\n"):
            self.assertEqual(migrate.Migration(linked).reference, alternate)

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
        self.file("tests/one.py")
        m = self.migration()
        before = (self.root / "migration/progress.json").read_bytes()

        def command(args, env):
            if args == [sys.executable, "tests/one.py"]:
                raise subprocess.CalledProcessError(1, args)

        with patch.object(m, "command", side_effect=command):
            with self.assertRaises(subprocess.CalledProcessError):
                m.accept(m.current(), "review")
        self.assertEqual((self.root / "migration/progress.json").read_bytes(), before)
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

    def test_artifacts_required_and_mapped(self):
        self.files += ["install.sh", "install.ps1", "scripts/bench.py", ".github/workflows/ci.yml",
                       "tests/mock.py", "tests/fixtures/sample.json"]
        with self.assertRaisesRegex(ValueError, "unmapped artifacts"):
            self.migration().inventory()
        self.plan["artifacts"] = [{"owner": "one", "patterns": ["install.sh", "install.ps1", "scripts/*"]},
                                  {"owner": "two", "patterns": [".github/*", "tests/mock.py", "tests/fixtures/*"]}]
        self.assertEqual(self.migration().inventory(), (1, 1))
        self.plan["artifacts"][1]["patterns"].append("scripts/*")
        with self.assertRaisesRegex(ValueError, "duplicate artifacts owners"):
            self.migration().inventory()
        self.plan["artifacts"][1]["patterns"][-1] = "tests/test_*.py"
        with self.assertRaisesRegex(ValueError, "stale glob"):
            self.migration().inventory()
        self.plan["artifacts"][1]["patterns"].pop()
        self.plan["artifacts"][1]["owner"] = "unknown"
        with self.assertRaisesRegex(ValueError, "unknown artifacts owner"):
            self.migration().inventory()

    def test_duplicate_and_stale_source_and_test_assignments(self):
        second = self.plan["tasks"][1]
        second["source"] = ["src/main.zig"]
        with self.assertRaisesRegex(ValueError, "duplicate source owners"):
            self.migration().inventory()
        second["source"] = ["src/missing*"]
        with self.assertRaisesRegex(ValueError, "stale glob"):
            self.migration().inventory()
        second["source"] = []
        second["reference_tests"] = ["test_first.py"]
        with self.assertRaisesRegex(ValueError, "duplicate tests owners"):
            self.migration().inventory()
        second["reference_tests"] = ["test_missing.py"]
        with self.assertRaisesRegex(ValueError, "unknown test"):
            self.migration().inventory()

    def test_duplicate_or_unsafe_gate(self):
        second = self.plan["tasks"][1]
        second["gate"] = self.plan["tasks"][0]["gate"]
        with self.assertRaisesRegex(ValueError, "duplicate parity gate"):
            self.migration()
        second["gate"] = "../elsewhere.py"
        with self.assertRaisesRegex(ValueError, "unsafe relative path"):
            self.migration()

    def test_case_schema(self):
        self.cases["baseline"] = "wrong"
        with self.assertRaisesRegex(ValueError, "cases baseline"):
            self.migration()
        self.cases["baseline"] = "abc"
        case = self.case()
        self.case()
        with self.assertRaisesRegex(ValueError, "duplicate case id"):
            self.migration()
        self.cases["cases"].pop()
        for changes, message in [
            ({"owner": "unknown"}, "unknown task"),
            ({"due": "unknown"}, "unknown task"),
            ({"owner": "two"}, "due before"),
            ({"id": ""}, "invalid or duplicate case id"),
            ({"tests": None}, "tests must be a list"),
            ({"tests": [{"path": "tests/one.py", "symbol": ""}]}, "missing test symbol"),
            ({"tests": [{"path": "README.md", "symbol": "example"}]}, "test must be Rust or Python"),
        ]:
            with self.subTest(changes=changes):
                saved = dict(case)
                case.update(changes)
                with self.assertRaisesRegex(ValueError, message):
                    self.migration()
                case.clear()
                case.update(saved)

    def test_unsafe_case_paths(self):
        case = self.case()
        for path in ("/absolute.py", "../outside.py", "tests/../one.py", "C:/one.py",
                     "tests\\one.py", "./one.py", "tests//one.py", ""):
            with self.subTest(path=path):
                case["reference"] = path
                with self.assertRaisesRegex(ValueError, "unsafe relative path"):
                    self.migration()
                case["reference"] = "src/main.zig"
                case["tests"] = [{"path": path, "symbol": "test_case"}]
                with self.assertRaisesRegex(ValueError, "unsafe relative path"):
                    self.migration()
                case["tests"] = []

    def test_symlink_cannot_escape_target(self):
        with tempfile.TemporaryDirectory() as outside:
            link = self.root / "outside"
            try:
                link.symlink_to(outside, target_is_directory=True)
            except (NotImplementedError, OSError):
                self.skipTest("symlinks unavailable")
            self.case(tests=[{"path": "outside/test.py", "symbol": "test_case"}])
            with self.assertRaisesRegex(ValueError, "escapes target repository"):
                self.migration()

    def test_case_reference_uses_pinned_tree(self):
        self.case(reference="src/main.zig")
        self.case(id="second-case")
        m = self.migration()
        self.assertEqual(m.inventory(), (1, 1))
        m.git.assert_called_once_with("ls-tree", "-r", "--name-only", "abc")
        self.case(id="third-case", reference="src/not-in-baseline.zig", due="two")
        self.file("reference/src/not-in-baseline.zig")
        with self.assertRaisesRegex(ValueError, "not in pinned baseline"):
            self.migration().inventory()

    def test_due_deferred_and_overdue_cases(self):
        first = self.case()
        deferred = self.case(id="deferred-case", due="two", reference="src/main.zig")
        self.file("tests/one.py", "def test_first_case_extra(): pass")
        m = self.migration()
        brief = m.prompt(m.current())
        self.assertIn("migration/execution-plan.md", brief)
        self.assertIn("Cases due by this slice: first-case", brief)
        self.assertIn("Deferred cases: deferred-case (due two)", brief)
        self.assert_blocked(m, "due case first-case has no tests")
        first["tests"] = [{"path": "src/provider.rs", "symbol": "test_first_case"}]
        self.assert_blocked(self.migration(), "missing test for due case")
        first["tests"] = [{"path": "tests/one.py", "symbol": "test_first_case"}]
        self.assert_blocked(self.migration(), "missing symbol")
        self.file("tests/one.py", "def test_first_case(): pass")
        m = self.migration()
        with patch.object(m, "command"), contextlib.redirect_stdout(io.StringIO()):
            m.check(m.current())  # deferred case needs no evidence yet
        self.progress["accepted"] = {"one": {}}
        self.file("tests/two.py")
        self.assert_blocked(self.migration(), "due case deferred-case has no tests")
        deferred["tests"] = [{"path": "src/provider.rs", "symbol": "test_deferred"}]
        self.file("src/provider.rs", "#[test] fn test_deferred() {}")
        self.file("tests/one.py")
        self.assert_blocked(self.migration(), "missing symbol.*first-case")
        self.file("tests/one.py", "def test_first_case(): pass")
        m = self.migration()
        with patch.object(m, "command"), contextlib.redirect_stdout(io.StringIO()):
            m.check(m.current())

    def test_final_check_runs_all_gates_in_isolation(self):
        self.progress["accepted"] = {"one": {}, "two": {}}
        self.file("tests/one.py")
        self.file("tests/two.py", "def test_last(): pass")
        self.case(owner="two", due="two", tests=[{"path": "tests/two.py", "symbol": "test_last"}])
        m = self.migration()
        self.assertIsNone(m.current())
        inherited = {name: "not-live-sentinel" for name in
                     ("HOME", "NIB_HOME", "CODEX_HOME", "USERPROFILE", "XDG_CONFIG_HOME",
                      "APPDATA", "LOCALAPPDATA", "NIB_PROVIDER", "NIB_API_KEY", "NIB_BASE_URL",
                      "NIB_MODEL", "OPENAI_API_KEY", "ANTHROPIC_API_KEY", "HTTPS_PROXY",
                      "PYTHONPATH", "CARGO_HOME", "RUSTUP_HOME", "NIB_TEST_BIN")}
        calls = []

        def command(args, env):
            calls.append(args)
            home = Path(env["HOME"])
            self.assertTrue(home.is_dir())
            self.assertNotEqual(env["HOME"], inherited["HOME"])
            for name in ("NIB_HOME", "CODEX_HOME", "USERPROFILE", "XDG_CONFIG_HOME", "APPDATA",
                         "LOCALAPPDATA", "XDG_DATA_HOME", "XDG_CACHE_HOME", "CLAUDE_CONFIG_DIR"):
                self.assertTrue(Path(env[name]).is_relative_to(home))
                self.assertTrue(Path(env[name]).is_dir())
            for name in ("NIB_PROVIDER", "OPENAI_API_KEY", "ANTHROPIC_API_KEY", "HTTPS_PROXY", "PYTHONPATH"):
                self.assertNotIn(name, env)
            for name in ("NIB_API_KEY", "NIB_BASE_URL", "NIB_MODEL"):
                self.assertEqual(env[name], "")
            if args[0] == sys.executable:
                self.assertNotIn("CARGO_HOME", env)
                self.assertNotIn("RUSTUP_HOME", env)
                self.assertEqual(Path(env["NIB_TEST_BIN"]).parent, self.root / "target/debug")
            homes.add(home)

        homes = set()
        before = (self.root / "migration/progress.json").read_bytes()
        with patch.dict(os.environ, inherited, clear=True), patch.object(m, "command", side_effect=command), \
                patch.object(migrate, "Migration", return_value=m), patch.object(sys, "argv", ["migrate.py", "check"]), \
                contextlib.redirect_stdout(io.StringIO()):
            migrate.main()
        self.assertEqual(calls, [
            ["cargo", "fmt", "--check"],
            ["cargo", "clippy", "--locked", "--all-targets", "--", "-D", "warnings"],
            ["cargo", "test", "--locked"],
            ["cargo", "build", "--locked"],
            *[[sys.executable, gate] for gate in ("tests/test_loop.py", "tests/test_migration.py",
                                                "tests/one.py", "tests/two.py")],
        ])
        self.assertTrue(homes)
        self.assertTrue(all(not home.exists() for home in homes))
        self.assertEqual((self.root / "migration/progress.json").read_bytes(), before)
        self.file("tests/two.py")
        with patch.object(m, "command") as command:
            with self.assertRaisesRegex(ValueError, "missing symbol"):
                m.check(None)
            command.assert_not_called()

    def test_native_transport_and_release_gate_use_correct_builds(self):
        streaming = "tests/parity/test_provider_streaming.py"
        release = "tests/parity/test_cli_release.py"
        self.plan["tasks"][0]["gate"] = streaming
        self.plan["tasks"][1]["gate"] = release
        self.progress["accepted"] = {"one": {}}
        self.file(streaming)
        self.file(release)
        m = self.migration()
        calls = []

        def command(args, env):
            calls.append((args, env.get("NIB_TEST_BIN")))

        with patch.object(migrate.sys, "platform", "linux"), patch.object(m, "command", side_effect=command), \
                contextlib.redirect_stdout(io.StringIO()):
            m.check(m.current())
        self.assertEqual(calls, [
            (["cargo", "fmt", "--check"], None),
            (["cargo", "clippy", "--locked", "--all-targets", "--", "-D", "warnings"], None),
            (["cargo", "test", "--locked"], None),
            (["cargo", "test", "--locked", "--bin", "nib",
              "provider::transport::tests::native_pending_tcp_connect_cancellation_releases_socket",
              "--", "--ignored", "--exact", "--test-threads=1"], None),
            (["cargo", "build", "--locked"], None),
            (["cargo", "build", "--locked", "--release"], None),
            *[([sys.executable, gate], str(self.root / "target/debug/nib"))
              for gate in ("tests/test_loop.py", "tests/test_migration.py", streaming)],
            ([sys.executable, release], str(self.root / "target/release/nib")),
        ])

    def test_actual_baseline_inventory(self):
        self.assertEqual(migrate.Migration(ROOT).inventory(), (166, 45))


if __name__ == "__main__":
    unittest.main()
