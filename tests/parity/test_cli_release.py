"""Exercise the release fast path against committed Git trees."""
import os
import hashlib
import io
import platform
import tarfile
import zipfile
import json
import tomllib
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager
import unittest

ROOT = Path(__file__).resolve().parents[2]
BIN = Path(os.environ.get("NIB_TEST_BIN", ROOT / "target/debug/nib")).resolve()
VERSION = tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]["version"]
sys.dont_write_bytecode = True
sys.path.insert(0, str(ROOT / "scripts"))
import release_artifact as artifact


def isolated(root):
    env = {k: v for k, v in os.environ.items() if not k.upper().startswith(
        ("NIB_", "CODEX_", "OPENAI_", "ANTHROPIC_", "DEEPSEEK_", "GIT_"))}
    env.update(HOME=str(root), USERPROFILE=str(root), NIB_HOME=str(root / "nib home"),
               CODEX_HOME=str(root / "codex home"), NIB_PROVIDER="invalid")
    return env


CLASSIFIER = Path(__file__).resolve().parents[2] / 'scripts/ci_release_metadata.py'


class ReleaseMetadataTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.repo = Path(temp.name)
        self.env = isolated(self.repo) | dict(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_COUNT='0')
        self.git('init', '-q', '-b', 'main')
        self.git('config', 'user.name', 'CI Test')
        self.git('config', 'user.email', 'ci@example.test')
        self.release('1.0.0')
        self.base = self.commit()

    def git(self, *args):
        return subprocess.check_output(['git', *args], cwd=self.repo, env=self.env, text=True).strip()

    def commit(self):
        self.git('add', '-A')
        self.git('commit', '-qm', 'fixture')
        return self.git('rev-parse', 'HEAD')

    def release(self, version='1.0.1', *, note_path=None, note=None, dependency='old-hash'):
        (self.repo / 'Cargo.toml').write_text(
            f'[package]\nname = "nib"\nversion = "{version}"\n[dependencies]\ndep = "{dependency}"\n')
        (self.repo / 'Cargo.lock').write_text(
            f'version = 4\n\n[[package]]\nname = "nib"\nversion = "{version}"\n')
        path = self.repo / 'docs/releases' / (note_path or f'{version}.md')
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(note if note is not None else
                        f'# nib {version}\n\nNotes.\n\n---\n\n# nib {version}（中文）\n\n发行说明。\n',
                        encoding='utf-8')
        return path

    def classify(self, *refs):
        return subprocess.run([sys.executable, CLASSIFIER, *refs], cwd=self.repo, env=self.env,
                              capture_output=True, text=True, check=False)

    def assert_mode(self, mode, *refs):
        result = self.classify(*refs)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), mode)

    def assert_invalid(self, message, *refs):
        result = self.classify(*refs)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(message, result.stderr)
        self.assertNotIn('metadata', result.stdout)

    def test_version_and_matching_bilingual_note(self):
        self.release()
        self.assert_mode('metadata', self.base, self.commit())

    def test_current_version_notes_only_and_empty_diff_use_full(self):
        self.release('1.0.0', note='Reworded notes.')
        self.assert_mode('full', self.base, self.commit())
        self.assert_mode('full', self.base, self.base)

    def test_mixed_change_uses_full_even_with_newline_in_filename(self):
        self.release()
        (self.repo / 'unknown\nchange').touch()
        self.assert_mode('full', self.base, self.commit())

    def test_dependency_change_uses_full_even_with_version_and_notes(self):
        self.release(dependency='new-hash')
        self.assert_mode('full', self.base, self.commit())

    def test_lock_dependency_change_uses_full(self):
        self.release()
        with (self.repo / 'Cargo.lock').open('a') as lock:
            lock.write('\n[[package]]\nname = "other"\nversion = "1.0.0"\n')
        self.assert_mode('full', self.base, self.commit())

    def test_stale_lock_uses_full(self):
        old = (self.repo / 'Cargo.lock').read_bytes()
        self.release()
        (self.repo / 'Cargo.lock').write_bytes(old)
        self.assert_mode('full', self.base, self.commit())

    def test_manifest_mode_change_uses_full(self):
        self.release()
        (self.repo / 'Cargo.toml').chmod(0o755)
        self.assert_mode('full', self.base, self.commit())

    def test_unknown_manifest_edit_uses_full(self):
        self.release()
        with (self.repo / 'Cargo.toml').open('a') as manifest:
            manifest.write('# trailing comment\n')
        self.assert_mode('full', self.base, self.commit())

    def test_invalid_version_syntax_blocks_fast_path(self):
        self.release('1.01.1')
        self.assert_invalid('stable X.Y.Z', self.base, self.commit())

    def test_absent_matching_note_blocks_fast_path(self):
        self.release().unlink()
        self.assert_invalid('expected a change to docs/releases/1.0.1.md', self.base, self.commit())

    def test_wrong_note_path_blocks_fast_path(self):
        self.release(note_path='1.0.2.md')
        self.assert_invalid('expected a change to docs/releases/1.0.1.md', self.base, self.commit())

    def test_wrong_heading_blocks_fast_path(self):
        note = self.release()
        note.write_text(note.read_text(encoding='utf-8').replace('1.0.1（中文）', '1.0.2（中文）'),
                        encoding='utf-8')
        self.assert_invalid('heading', self.base, self.commit())

    def test_empty_chinese_body_blocks_fast_path(self):
        self.release(note='# nib 1.0.1\n\nNotes.\n---\n# nib 1.0.1（中文）\n')
        self.assert_invalid('nonempty body', self.base, self.commit())

    def test_symlink_note_blocks_fast_path(self):
        note = self.release()
        note.unlink()
        note.symlink_to('1.0.0.md')
        self.assert_invalid('regular, non-executable', self.base, self.commit())

    def test_missing_history_fails_closed(self):
        self.assert_mode('full', 'missing-base', self.base)
        self.assert_mode('full', self.base, 'missing-head')

    def test_pr_compares_merge_base_and_pinned_merge_snapshot(self):
        self.git('switch', '-qc', 'release')
        self.release()
        head = self.commit()
        self.git('switch', '-q', 'main')
        (self.repo / 'new-on-base').touch()
        advanced_base = self.commit()
        self.git('merge', '--no-ff', '--no-edit', 'release')
        merge = self.git('rev-parse', 'HEAD')
        self.assert_mode('metadata', advanced_base, head, merge)
        self.assert_mode('full', self.base, head, merge)  # Stale base SHA.

        (self.repo / 'unexpected-integration-change').touch()
        self.git('add', '-A')
        self.git('commit', '--amend', '--no-edit')
        self.assert_mode('full', advanced_base, head, 'HEAD')

    def test_pr_with_mixed_authored_diff_uses_full_even_if_base_already_has_app_change(self):
        self.git('switch', '-qc', 'mixed')
        self.release()
        (self.repo / 'app').touch()
        head = self.commit()
        self.git('switch', '-q', 'main')
        (self.repo / 'app').touch()
        advanced_base = self.commit()
        self.git('merge', '--no-ff', '--no-edit', 'mixed')
        self.assert_mode('metadata', advanced_base, 'HEAD')
        self.assert_mode('full', advanced_base, head, 'HEAD')



class CliTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="nib cli 测试 ")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.env = isolated(self.root)

    def invoke(self, *args, input=b""):
        return subprocess.run([str(BIN), *args], cwd=self.root, env=self.env,
                              input=input, capture_output=True, timeout=5)

    def test_help_without_configuration(self):
        # Malformed config must not block help or produce Session files.
        home = Path(self.env["NIB_HOME"])
        home.mkdir()
        (home / "config.toml").write_text("[malformed")
        for args in (["--help"], ["-h"], ["ask", "--help"]):
            result = self.invoke(*args)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn(b"Usage:", result.stdout)
            self.assertIn(b"Ctrl+O", result.stdout)
            self.assertEqual(result.stderr, b"")
        for args in (["--x"], ["ask", "--x"], ["ask", "prompt", "--x"]):
            result = self.invoke(*args)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(result.stderr, "nib: Unknown option: --x · run nib --help\n".encode())
        self.assertEqual(list(home.iterdir()), [home / "config.toml"])

    def test_help_active_provider(self):
        home = Path(self.env["NIB_HOME"])
        home.mkdir()
        config = home / "config.toml"
        custom = """[providers.mysite]
protocol = "chat_completions"
base_url = "http://127.0.0.1:1/v1"
model = "custom-model"
context_window = 128000
"""
        for provider, text, expected in (
            ("mysite", custom, "mysite"),
            ("openai", custom, "openai"),
            ("openai", "[malformed", "unavailable (invalid configuration)"),
        ):
            with self.subTest(expected=expected):
                self.env["NIB_PROVIDER"] = provider
                config.write_text(text)
                result = self.invoke("--help")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stderr, b"")
                self.assertIn(b"Usage:", result.stdout)
                self.assertIn(b"Ctrl+O", result.stdout)
                self.assertTrue(result.stdout.endswith(f"\nActive provider: {expected}\n".encode()),
                                result.stdout)
                self.assertEqual(list(home.iterdir()), [config])

    def lite_fixture(self, session_id, output, cwd=None):
        home = Path(self.env["NIB_HOME"])
        sessions = home / "sessions"
        sessions.mkdir(parents=True, exist_ok=True)
        (home / "config.toml").write_text("[malformed")
        path = sessions / (session_id + ".jsonl")
        code = 'await tools.write({path:"proof",content:"executed"})'
        calls = [
            {"id": "skip", "function": {"name": "other", "arguments": "{}"}},
            {"id": "a", "function": {"name": "run", "arguments": json.dumps({"code": code})}},
            {"id": "b", "function": {"name": "rerun", "arguments": "malformed"}},
            {"id": "c", "function": {"name": "run", "arguments": "{}"}},
        ]
        rows = [
            {"from": 0, "cwd": str((cwd or self.root).resolve()), "provider": "custom",
             "custom_provider": "offline", "model": "old", "messages": [{"role": "system"}]},
            {"from": 1, "messages": [{"role": "user", "content": "private prompt"}]},
            {"from": 2, "messages": [
                {"role": "assistant", "tool_calls": calls},
                {"role": "tool", "tool_call_id": "b", "content": "failed\x1b[2J\r\n"},
                {"role": "tool", "tool_call_id": "a", "content": "folded private delivery"},
                {"role": "tool", "tool_call_id": "c", "content": "background placeholder"},
            ], "run_results": [
                {"tool_call_id": "a", "ok": True, "output": output},
                {"tool_call_id": "b", "ok": False},
                {"tool_call_id": "c", "background_id": "task-1"},
            ]},
            {"from": 6, "model": "saved\nmodel", "selected_effort": "high", "messages": []},
            {"from": 0, "messages": [{"role": "assistant", "tool_calls": calls}]},
        ]
        path.write_bytes(b"".join(json.dumps(row).encode() + b"\n" for row in rows))
        return path

    def test_lite_read_only_navigation(self):
        sid = "a" * 32
        log = self.lite_fixture(sid, "saved 文本")
        with log.open("ab") as f:
            f.write(b'{"from":1,"messages":[')
        self.lite_fixture("b" * 32, "wrong directory", self.root / "other")
        proof = self.root / "proof"
        proof.write_text("do not rerun")
        before = {p: p.read_bytes() for p in self.root.rglob("*") if p.is_file()}
        for selection in (("--resume", sid), ("-c",), ("--continue",)):
            with self.subTest(selection=selection):
                result = self.invoke("--lite", *selection, input=(
                    b"/help\n/status\n/run 2\n/run 999\n/run 0\n/run 3\n/run 01\n/quit\nignored\n"))
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stderr, b"")
                shown = result.stdout.decode()
                self.assertTrue(shown.startswith("nib > /help"))
                for text in ("/status", "/run N", "/quit", f"Saved Session: {sid}",
                             "Provider: offline\nModel: saved\\x0amodel\nEffort: high",
                             "Runs: 3\nRun 1 · completed\nRun 2 · failed",
                             "Run 2 output\nfailed\\x1b[2J\\x0d\n", "No such Run",
                             "Use /run N", "No saved output", "Run 1 output\nsaved 文本\n"):
                    self.assertIn(text, shown)
                for text in ("private", "wrong directory", "placeholder", "tools.write", "\x1b"):
                    self.assertNotIn(text, shown)
        self.assertEqual(before, {p: p.read_bytes() for p in self.root.rglob("*") if p.is_file()})

    @contextmanager
    def lite_navigation(self, *selection):
        # Synchronize mutations with the flushed prompt, not process startup.
        transcript = self.root / "transcript"
        with transcript.open("wb") as output, subprocess.Popen(
                [str(BIN), "--lite", *selection], cwd=self.root, env=self.env,
                stdin=subprocess.PIPE, stdout=output, stderr=subprocess.PIPE) as proc:
            offset = 0

            def command(line=None):
                nonlocal offset
                if line is not None:
                    proc.stdin.write(line.encode() + b"\n")
                    proc.stdin.flush()
                deadline = time.monotonic() + 5
                while True:
                    chunk = transcript.read_bytes()[offset:]
                    if chunk.endswith(b"nib > "):
                        offset += len(chunk)
                        return chunk[:-6].decode()
                    if proc.poll() is not None or time.monotonic() >= deadline:
                        self.fail(f"Missing Lite prompt after {line!r}: {chunk!r}")
                    time.sleep(0.01)

            try:
                self.assertEqual(command(), "")
                yield command
                _, errors = proc.communicate(b"/quit\n", timeout=5)
                self.assertEqual(proc.returncode, 0, errors)
                self.assertEqual(errors, b"")
            finally:
                if proc.poll() is None:
                    proc.kill()

    def test_lite_refresh_appends_and_completion(self):
        sid = "a" * 32
        log = self.lite_fixture(sid, "original")
        # The fixture ends with a history replacement, not another Run.
        row = {"from": 1, "model": "updated", "messages": [
            {"role": "assistant", "tool_calls": [
                {"id": "d", "function": {"name": "run", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "d", "content": "appended"}]}
        with self.lite_navigation("--resume", sid) as command:
            self.assertIn("No such Run", command("/run 4"))
            with log.open("ab") as f:
                f.write(json.dumps(row).encode())
            partial = log.read_bytes()
            self.assertIn("Runs: 3", command("/status"))
            self.assertIn("No such Run", command("/run 4"))
            self.assertEqual(log.read_bytes(), partial)
            with log.open("ab") as f:
                f.write(b"\n")
            self.assertEqual(command("/run 4"), "Run 4 output\nappended\n")
            self.assertIn("Model: updated", command("/status"))
            self.assertIn("No saved output", command("/run 3"))
            event = {"id": "task-1", "state": "finished",
                     "completion": {"step": 1, "run_index": 3, "ok": True, "output": "done"}}
            with log.open("a") as f:
                f.write(json.dumps({"background": event}) + "\n")
                f.write('{"from":3,"messages":[')
            saved = log.read_bytes()
            status = command("/status")
            self.assertIn("Runs: 4", status)
            self.assertIn("Run 3 · completed", status)
            self.assertEqual(command("/run 3"), "Run 3 output\ndone\n")
            self.assertEqual(command("/run 1"), "Run 1 output\noriginal\n")
            self.assertEqual(log.read_bytes(), saved)
        self.assertFalse((self.root / "proof").exists())

    def test_lite_reused_background_id_and_repeated_receipts(self):
        sid = "a" * 32
        log = self.lite_fixture(sid, "foreground")

        def event(step, index, output, ok=True, **fields):
            return {"id": "task-1", "kind": "run", "state": "finished",
                    "completion": {"step": step, "run_index": index, "output": output,
                                   "ok": ok}, **fields}

        def receipt(e):
            return {"via": "fold", "event": e}

        first = event(1, 3, "first")
        second = event(2, 0, "second", False)
        rows = [
            {"background": first},
            # Reuse both IDs after the fixture's history replacement.
            {"from": 1, "messages": [
                {"role": "assistant", "tool_calls": [
                    {"id": "c", "function": {"name": "run", "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "c", "content": "placeholder"}],
             "run_results": [{"tool_call_id": "c", "background_id": "task-1"}],
             "deliveries": [receipt(first), receipt(first)]},
            {"from": 3, "messages": [{"role": "user", "background_id": "task-1",
                                      "background_run": second["completion"]}],
             "deliveries": []},
            {"from": 4, "messages": [], "deliveries": [
                receipt(dict(second, kind="bash")), receipt(dict(second, state="lost")),
                receipt(event(1, 1, "wrong foreground")), receipt(event(1, 3, "stale", id="other"))]},
        ]
        with log.open("a") as f:
            for row in rows:
                f.write(json.dumps(row) + "\n")
        with self.lite_navigation("--resume", sid) as command:
            saved = log.read_bytes()
            self.assertIn("Run 4 · background (no saved completion)", command("/status"))
            self.assertIn("No saved output", command("/run 4"))
            self.assertEqual(command("/run 1"), "Run 1 output\nforeground\n")
            self.assertEqual(command("/run 3"), "Run 3 output\nfirst\n")
            self.assertEqual(log.read_bytes(), saved)
            with log.open("a") as f:
                f.write(json.dumps({"background": event(2, 0, "earlier")}) + "\n")
                f.write(json.dumps({"from": 4, "messages": [], "deliveries": [
                    receipt(second), receipt(first), receipt(second),
                    receipt(event(2, 0, "stale", id="other"))]}) + "\n")
            saved = log.read_bytes()
            self.assertIn("Run 3 · completed\nRun 4 · failed", command("/status"))
            self.assertEqual(command("/run 4"), "Run 4 output\nsecond\n")
            self.assertEqual(command("/run 3"), "Run 3 output\nfirst\n")
            self.assertEqual(log.read_bytes(), saved)
        self.assertFalse((self.root / "proof").exists())

    def test_lite_legacy_completion_and_folded_output(self):
        sid = "b" * 32
        log = self.lite_fixture(sid, "unused")
        header, _, runs, *_ = map(json.loads, log.read_text().splitlines())
        header["tuning"] = {"delivery": "tool"}
        runs["from"] = 1
        runs["messages"][2]["content"] = "文\nInbox: private"
        runs["run_results"][0] = {"tool_call_id": "a", "output_bytes": 3}
        del runs["run_results"][1]  # Legacy Run without an explicit result.
        legacy = {"role": "user", "source": "background", "background_id": "task-1",
                  "background_run": {"step": 1, "run_index": 3, "ok": True, "output": "done"}}
        rows = [header, runs, {"from": 5, "messages": [
            legacy, dict(legacy, id="task-1", background_id="other",
                         background_run=dict(legacy["background_run"], output="stale")),
            dict(legacy, background_run=dict(legacy["background_run"], run_index=2,
                                             output="legacy"))]}]
        saved = "".join(json.dumps(row) + "\n" for row in rows).encode()
        log.write_bytes(saved)
        with self.lite_navigation("--resume", sid) as command:
            self.assertEqual(command("/run 1"), "Run 1 output\n文\n")
            self.assertEqual(command("/run 2"), "Run 2 output\nlegacy\n")
            self.assertEqual(command("/run 3"), "Run 3 output\ndone\n")
        self.assertEqual(log.read_bytes(), saved)
        self.assertFalse((self.root / "proof").exists())

    def test_lite_refresh_replacement_and_recovery(self):
        sid = "a" * 32
        log = self.lite_fixture(sid, "before")
        with self.lite_navigation("--resume", sid) as command:
            self.assertIn("before", command("/run 1"))
            replacement = self.root / "replacement"
            updated = log.read_bytes().replace(b"before", b"after!")
            replacement.write_bytes(updated)
            replacement.replace(log)
            other = self.lite_fixture("b" * 32, "other session")
            os.utime(other, (log.stat().st_mtime + 10,) * 2)
            self.assertEqual(command("/run 1"), "Run 1 output\nafter!\n")
            log.write_bytes(b"not json\n")
            self.assertIn("Cannot refresh", command("/status"))
            self.assertEqual(log.read_bytes(), b"not json\n")
            with log.open("wb") as f:
                f.truncate(64 * 1024 * 1024 + 1)
            self.assertIn("exceeds 64 MiB", command("/run 1"))
            log.unlink()
            if os.name == "posix":
                log.symlink_to(other)
                self.assertIn("Cannot refresh", command("/run 1"))
                log.unlink()
            self.assertIn("Cannot refresh", command("/run 1"))
            log.write_bytes(updated)
            self.assertEqual(command("/run 1"), "Run 1 output\nafter!\n")
        with self.lite_navigation("-c") as command:
            self.assertIn("other session", command("/run 1"))
            os.utime(log, (other.stat().st_mtime + 10,) * 2)
            self.assertIn("after!", command("/run 1"))
            self.assertIn(f"Saved Session: {sid}", command("/status"))

    def test_lite_background_and_verified_output(self):
        sid = "d" * 32
        data = b"full saved output"
        folder = Path(self.env["NIB_HOME"]) / "sessions" / (sid + ".outputs")
        artifact = folder / (hashlib.sha256(data).hexdigest()[:32] + ".txt")
        log = self.lite_fixture(sid, f"preview\n[full output: {artifact}]")
        event = {"id": "task-1", "state": "finished",
                 "completion": {"step": 1, "run_index": 3, "ok": True, "output": "finished task"}}
        with log.open("a") as f:
            f.write(json.dumps({"background": event}) + "\n")
        folder.mkdir()
        artifact.write_bytes(data)
        args = ("--lite", "--resume", sid)
        result = self.invoke(*args, input=b"/run 1\n/run 3\n/quit\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(b"Run 1 output\nfull saved output\n", result.stdout)
        self.assertIn(b"Run 3 output\nfinished task\n", result.stdout)
        artifact.write_bytes(b"tampered")
        result = self.invoke(*args, input=b"/run 1\n")
        self.assertIn(b"Run 1 output\npreview\n", result.stdout)
        self.assertNotIn(b"tampered", result.stdout)
        if os.name == "posix":
            outside = self.root / "outside"
            outside.write_bytes(data)
            artifact.unlink()
            artifact.symlink_to(outside)
            result = self.invoke(*args, input=b"/run 1\n")
            self.assertNotIn(data, result.stdout)
            self.assertIn(b"preview", result.stdout)

    def test_lite_explicit_offline_dispatch(self):
        sid = "e" * 32
        for args in (("--lite", "--resume", "A" * 32), ("--lite", "--resume", "../outside"),
                     ("--lite", "-c", "--resume", sid), ("--lite", "ask", "hello"),
                     ("--lite", "--help"), ("--lite", "--effort", "high"),
                     ("--lite", "--resume", sid), ("__lite_turn", "x", "ask", "-")):
            with self.subTest(args=args):
                result = self.invoke(*args)
                self.assertEqual(result.returncode, 1)
                self.assertEqual(result.stdout, b"")
        result = self.invoke("--lite", input=b"live prompt\n")
        self.assertEqual(result.returncode, 1)
        self.assertIn(b"does not support live Turns", result.stderr)
        self.assertFalse(Path(self.env["NIB_HOME"]).exists())
        self.lite_fixture(sid, "must not auto-select")
        result = self.invoke("--lite", input=b"x" * 16385 + b"\n\xff\n/status\n/run 1\n/quit\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        for text in (b"line limit", b"not valid UTF-8", b"No saved Session selected", b"No runs"):
            self.assertIn(text, result.stdout)
        self.assertNotIn(b"must not auto-select", result.stdout)
        del self.env["NIB_HOME"]
        result = self.invoke("--lite", "--resume", sid)
        self.assertEqual(result.returncode, 1)
        self.assertIn(b"explicit NIB_HOME", result.stderr)

    def test_version(self):
        for flag in ("--version", "-V"):
            result = self.invoke(flag)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.decode().strip(), f"nib {VERSION}")
            self.assertEqual(result.stderr, b"")

    def test_machine_error_code_stays_stable(self):
        result = self.invoke("ask", "--json")
        self.assertEqual(result.returncode, 1)
        self.assertEqual(json.loads(result.stdout)["error"]["message"], "MissingPrompt")
        self.assertEqual(result.stderr, b"")

    def test_missing_prompt_with_nonterminal_input(self):
        result = self.invoke("ask", input=b"ignored\n")
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, b"")
        self.assertIn(b"Missing prompt", result.stderr)

    def test_invalid_options(self):
        for args, message in [
            (["--resume"], "MissingSessionId"),
            (["--resume", "../outside"], "32 lowercase hexadecimal"),
            (["-c", "--resume", "a" * 32], "Conflicting resume"),
            (["--effort"], "Use --effort"),
            (["ask", "--effort", "unknown", "prompt"], "Use --effort"),
        ]:
            with self.subTest(args=args):
                result = self.invoke(*args)
                self.assertEqual(result.returncode, 1)
                self.assertIn(message.encode(), result.stderr)
                self.assertEqual(result.stdout, b"")

    @unittest.skipUnless(os.name == "posix", "requires byte-valued argv")
    def test_invalid_prompt_utf8(self):
        for args, stdin in [([b"bad\xff"], b""), ([b"-"], b"bad\xff")]:
            with self.subTest(args=args):
                result = self.invoke("ask", *args, input=stdin)
                self.assertEqual(result.returncode, 1)
                self.assertEqual(result.stdout, b"")
                self.assertEqual(result.stderr, b"nib: Prompt is not valid UTF-8\n")

    @unittest.skipUnless(os.name == "posix", "requires a PTY")
    def test_terminal_prompt(self):
        import errno
        import pty
        import select
        import time

        for text, status in [(b" \n", 0), (b"\x04", 0), (b"a request\n", 1), (b"bad\xff\n", 1)]:
            with self.subTest(text=text):
                master, slave = pty.openpty()
                try:
                    child = subprocess.Popen([str(BIN), "ask"], cwd=self.root, env=self.env,
                                             stdin=slave, stderr=slave, stdout=subprocess.PIPE)
                finally:
                    os.close(slave)
                screen = bytearray()
                try:
                    deadline = time.monotonic() + 5

                    def drain():
                        if not select.select([master], [], [], max(0, deadline - time.monotonic()))[0]:
                            self.fail(f"Timed out reading terminal: {screen!r}")
                        try:
                            chunk = os.read(master, 4096)
                        except OSError as error:
                            if error.errno != errno.EIO:
                                raise
                            chunk = b""
                        screen.extend(chunk)
                        return bool(chunk)

                    while b"nib > " not in screen and drain():
                        pass
                    self.assertIn(b"nib > ", screen)
                    os.write(master, text)
                    while drain():
                        pass
                    stdout, _ = child.communicate(timeout=5)
                    self.assertEqual(child.returncode, status, screen)
                    self.assertEqual(stdout, b"")
                    self.assertEqual(b"nib:" in screen, status != 0)
                    self.assertNotIn(b"\x1b[2K", screen)
                    if text == b"bad\xff\n":
                        self.assertIn(b"nib: Prompt is not valid UTF-8", screen)
                finally:
                    if child.poll() is None:
                        child.kill()
                    child.communicate(timeout=5)
                    os.close(master)

    def test_basic_js_smoke(self):
        result = self.invoke("js", "console.log(40+2)")
        self.assertEqual(result.returncode, 0, result.stderr)
        # The Rust prototype preserves its existing JSON preview contract.
        self.assertEqual(json.loads(result.stdout)["logs"], "42\n")

    def test_unavailable_install_update_do_not_touch_home(self):
        result = self.invoke("update", "9.9.9")
        self.assertEqual(result.returncode, 1)
        self.assertIn(b"unavailable", result.stderr)
        self.assertEqual(list(self.root.iterdir()), [])


class ArtifactTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="release-fixture-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.payload = b"test"

    def archive(self, os_name, arch, *, filename=None, kind=None, extra=False, mode=0o755):
        path = self.root / artifact.asset_name(os_name, arch)
        if path.suffix == ".zip":
            with zipfile.ZipFile(path, "w") as z:
                info = zipfile.ZipInfo(filename or "nib.exe")
                if kind == "link":
                    info.create_system = 3
                    info.external_attr = 0o120777 << 16
                z.writestr(info, self.payload)
                if extra:
                    z.writestr("extra", b"extra")
        else:
            with tarfile.open(path, "w:gz") as t:
                info = tarfile.TarInfo(filename or "nib")
                info.mode = mode
                if kind == "link":
                    info.type = tarfile.SYMTYPE
                    info.linkname = "elsewhere"
                    t.addfile(info)
                else:
                    info.size = len(self.payload)
                    t.addfile(info, io.BytesIO(self.payload))
                if extra:
                    t.addfile(tarfile.TarInfo("extra"))
        self.sums(path)
        return path

    def sums(self, path):
        (self.root / "SHA256SUMS").write_text(
            f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n")

    def test_release_versions_platforms_and_checksums(self):
        self.assertEqual(artifact.stable_version("v0.8.0"), "0.8.0")
        with self.assertRaises(ValueError):
            artifact.stable_version("../bad")
        self.assertTrue(artifact.newer("0.9.0", "v0.8.0"))
        self.assertFalse(artifact.newer("0.8.0", "0.8.0"))
        self.assertFalse(artifact.newer("0.8.0", "0.9.0"))
        for os_name, arch, expected in [
            ("Linux", "amd64", "nib-x86_64-linux.tar.gz"),
            ("Linux", "aarch64", "nib-aarch64-linux.tar.gz"),
            ("Darwin", "arm64", "nib-aarch64-macos.tar.gz"),
            ("Windows", "AMD64", "nib-x86_64-windows-preview.zip"),
        ]:
            with self.subTest(platform=expected):
                self.assertEqual(self.archive(os_name, arch).name, expected)
                self.assertEqual(artifact.verify(self.root, os_name, arch),
                                 hashlib.sha256(self.payload).hexdigest())
        for pair in [("windows", "aarch64"), ("macos", "x86_64"), ("linux", "riscv64")]:
            with self.assertRaisesRegex(ValueError, "Unsupported platform"):
                artifact.asset_name(*pair)

    def test_checksum_failure_preserves_artifact(self):
        path = self.archive("linux", "x86_64")
        original = path.read_bytes()
        sums = self.root / "SHA256SUMS"
        good = sums.read_text()
        for bad, message in [
            ("0" * 64 + "  " + path.name, "Checksum mismatch"),
            ("bad  " + path.name, "Invalid checksum"),
            ("", "Missing or duplicate"),
            (good * 2, "Missing or duplicate"),
        ]:
            sums.write_text(bad)
            with self.assertRaisesRegex(ValueError, message):
                artifact.verify(self.root, "linux", "x86_64")
            self.assertEqual(path.read_bytes(), original)
            self.assertEqual(set(self.root.iterdir()), {path, sums})
        sums.write_text(good)
        self.assertEqual(artifact.verify(self.root, "linux", "x86_64"),
                         hashlib.sha256(self.payload).hexdigest())

    def test_invalid_archives(self):
        for os_name in ("linux", "windows"):
            for options in (dict(filename="../nib"), dict(kind="link"), dict(extra=True)):
                with self.subTest(os=os_name, options=options):
                    self.archive(os_name, "x86_64", **options)
                    with self.assertRaisesRegex(ValueError, "Invalid archive"):
                        artifact.verify(self.root, os_name, "x86_64")

    def test_worktree_binary_package(self):
        # Native build packaging smoke: no execution of any archive content.
        os_name, arch = platform.system(), platform.machine()
        try:
            artifact.asset_name(os_name, arch)
        except ValueError:
            self.skipTest("native build target is not a supported release platform")
        self.payload = BIN.read_bytes()
        path = self.archive(os_name, arch)
        result = subprocess.run([sys.executable, ROOT / "scripts/release_artifact.py",
                                 self.root, os_name, arch], env=isolated(self.root),
                                cwd=self.root, capture_output=True, text=True, timeout=20)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(path.name, result.stdout)
        self.assertIn(hashlib.sha256(self.payload).hexdigest(), result.stdout)


class TerminalAsk:
    def __init__(self, cwd, env, clear_utf8=False):
        import pty
        import termios
        self.master, slave = pty.openpty()
        self.screen = bytearray()
        self.iutf8 = getattr(termios, "IUTF8", 0x4000)
        self.initial = termios.tcgetattr(slave)
        try:
            if clear_utf8:
                self.initial[0] &= ~self.iutf8
                self.initial[6][termios.VERASE] = b"\x7f"
                termios.tcsetattr(slave, termios.TCSANOW, self.initial)
            self.child = subprocess.Popen([str(BIN), "ask"], cwd=cwd, env=env,
                                          stdin=slave, stderr=slave, stdout=subprocess.PIPE)
        except BaseException:
            os.close(self.master)
            raise
        finally:
            os.close(slave)

    def __enter__(self):
        return self

    def __exit__(self, *_):
        if self.child.poll() is None:
            self.child.kill()
        self.child.communicate(timeout=5)
        os.close(self.master)

    def send(self, text):
        os.write(self.master, text)

    def until(self, text):
        import errno
        import select
        import time
        deadline = time.monotonic() + 8
        while text is None or text not in self.screen:
            if not select.select([self.master], [], [], max(0, deadline-time.monotonic()))[0]:
                raise AssertionError(f"Timed out reading terminal: {self.screen!r}")
            try:
                chunk = os.read(self.master, 8192)
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
                chunk = b""
            if not chunk:
                if text is not None:
                    raise AssertionError(f"Terminal closed before {text!r}: {self.screen!r}")
                return
            self.screen.extend(chunk)

    def finish(self, code):
        self.until(None)
        stdout, _ = self.child.communicate(timeout=5)
        assert self.child.returncode == code, (self.child.returncode, self.screen)
        return stdout


@unittest.skipUnless(sys.platform == "darwin", "requires native macOS PTY")
class MacPromptTest(unittest.TestCase):
    def setUp(self):
        sys.path.insert(0, str(ROOT / "tests"))
        import test_loop
        test_loop.LoopTest.setUp(self)
        self.addCleanup(test_loop.LoopTest.tearDown, self)
        self.env["TERM"] = "dumb"
        self.replies.append(test_loop.answer("mock answer"))

    def test_terminal_utf8_erase_and_restore(self):
        import signal
        import termios
        for sig in (None, signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
            with self.subTest(sig=sig), TerminalAsk(self.cwd, self.env, clear_utf8=True) as term:
                term.until(b"nib > ")
                self.assertTrue(termios.tcgetattr(term.master)[0] & term.iutf8)
                if sig is None:
                    term.send("中文错".encode() + b"\x7f" + "测试 again\n".encode())
                    self.assertEqual(term.finish(0), b"mock answer\n")
                else:
                    term.child.send_signal(sig)
                    self.assertEqual(term.finish(-sig), b"")
                self.assertEqual(termios.tcgetattr(term.master), term.initial)
        self.assertEqual(len(self.requests), 1)
        users = [m["content"] for m in self.requests[0][2]["messages"] if m["role"] == "user"]
        self.assertEqual(users, ["中文测试 again"])

    def test_terminal_ask_status_and_final_answer(self):
        import signal
        from test_provider_streaming import Mock, delta

        mock = Mock()
        self.addCleanup(mock.close)
        self.env.update(NIB_BASE_URL=f"http://127.0.0.1:{mock.server_port}/v1",
                        NIB_PROVIDER="chat_completions", TERM="xterm-256color")

        def serve(h, body, _attempt):
            h.begin()
            if any(m.get("role") == "tool" for m in body["messages"]):
                h.chunk(delta(content="Final answer.\n"))
                h.finish_stream()
                return
            h.pause(.65)
            h.chunk(delta(content="intermediate model text"))
            code = 'const start=Date.now(); while(Date.now()-start<650){}; console.log("hidden output"); 42'
            h.chunk(delta(tool_calls=[{"index": 0, "id": "c1", "function": {
                "name": "run", "arguments": json.dumps({"code": code})}}]))
            h.finish_stream("tool_calls")

        mock.serve = serve
        with TerminalAsk(self.cwd, self.env) as term:
            term.until(b"nib > ")
            term.send(b"count it once\n")
            term.until(b"Waiting for model")
            term.until(b"Running script")
            self.assertEqual(term.finish(0), b"Final answer.\n")
            self.assertTrue(term.screen.endswith(b"\r\x1b[2K"), term.screen)
            self.assertNotIn(b"intermediate model text", term.screen)
            self.assertNotIn(b"hidden output", term.screen)
            self.assertNotIn(b"turn:", term.screen)
        requests = mock.observed()
        self.assertEqual(len(requests), 2)
        users = [m["content"] for m in requests[0]["body"]["messages"] if m["role"] == "user"]
        self.assertEqual(users, ["count it once"])
        with TerminalAsk(self.cwd, self.env) as term:
            term.until(b"nib > ")
            term.send(b"cancel me\n")
            term.until(b"Running script")
            term.child.send_signal(signal.SIGINT)
            self.assertEqual(term.finish(1), b"")
            self.assertIn(b"\r\x1b[2Knib:", term.screen)
        self.assertEqual(len(mock.observed()), 3)
        self.assertFalse(mock.errors, mock.errors)


if __name__ == "__main__":
    unittest.main(verbosity=2)
