"""Offline platform boundary checks against the worktree nib binary.

Native fixture lifecycle and cwd checks live in src/platform/process.rs.
The CLI tests establish configuration validation and the lack of model dispatch,
not integrated hook execution or OS sandbox parity.
"""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

BIN = Path(os.environ.get("NIB_TEST_BIN", Path(__file__).resolve().parents[2] / "target/debug/nib")).resolve()


class PlatformBoundary(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="nib-platform-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.cwd = self.root / "workspace"
        self.nib = self.root / "nib"
        self.codex = self.root / "codex"
        for path in (self.cwd, self.nib, self.codex):
            path.mkdir()
        self.config = self.nib / "config.toml"
        self.env = {k: os.environ[k] for k in ("PATH", "SYSTEMROOT", "TMPDIR") if k in os.environ}
        self.env.update(HOME=str(self.root), USERPROFILE=str(self.root),
                        NIB_HOME=str(self.nib), CODEX_HOME=str(self.codex),
                        NIB_BASE_URL="http://127.0.0.1:1/v1", NIB_MODEL="mock",
                        NIB_PROVIDER="chat_completions", NIB_API_KEY="synthetic-provider-key",
                        CUSTOM_TOKEN="synthetic-custom-key")

    def invoke(self, *args):
        return subprocess.run([str(BIN), *args], cwd=self.cwd, env=self.env,
                              capture_output=True, text=True, timeout=10)

    def test_default_and_configured_hooks_are_inert_in_standalone_run(self):
        for config in ("", '[hooks]\nafter_edit = ["touch should-not-run"]\n'
                           'turn_end = ["touch should-not-run"]\n'):
            with self.subTest(config=config):
                self.config.write_text(config)
                result = self.invoke("config", "show")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(json.loads(result.stdout)["model"], "mock")
                result = self.invoke("js", "42")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(json.loads(result.stdout)["value"], "42")
                self.assertFalse((self.cwd / "should-not-run").exists())

    def test_invalid_hook_configuration_does_not_echo_secrets(self):
        for value in ('after_edit = "synthetic-hook-secret"',
                      'turn_end = [1]',
                      'turn_end = ["synthetic-hook-secret\\nsecond"]',
                      'after_edit = [""]',
                      'synthetic-hook-secret = []'):
            with self.subTest(value=value):
                self.config.write_text("[hooks]\n" + value)
                result = self.invoke("config", "show")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Invalid hooks configuration", result.stderr)
                self.assertNotIn("synthetic-hook-secret", result.stdout + result.stderr)
                self.assertNotIn("synthetic-provider-key", result.stdout + result.stderr)
                self.assertNotIn("synthetic-custom-key", result.stdout + result.stderr)

    def test_config_show_does_not_disclose_hook_commands(self):
        self.config.write_text('[hooks]\nafter_edit = ["synthetic-hook-secret"]\n'
                               'turn_end = ["notify"]\n')
        result = self.invoke("config", "show")
        self.assertEqual(result.returncode, 0, result.stderr)
        for secret in ("synthetic-hook-secret", "synthetic-provider-key", "synthetic-custom-key"):
            self.assertNotIn(secret, result.stdout + result.stderr)

    def test_model_code_has_no_process_or_hook_capability(self):
        self.config.write_text('[hooks]\nafter_edit = ["touch should-not-run"]\n')
        result = self.invoke("js", "[typeof tools.bash, typeof tools.spawn, "
                             "typeof tools.hook, typeof process, typeof require]")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(json.loads(result.stdout)["value"]), ["undefined"] * 5)
        self.assertFalse((self.cwd / "should-not-run").exists())


if __name__ == "__main__":
    unittest.main()
