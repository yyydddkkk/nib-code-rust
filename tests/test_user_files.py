"""Explicit user file CLI, not a reference model-tool parity test."""
import errno
import json
import os
from pathlib import Path
import select
import subprocess
import tempfile
import time
import unittest

BIN = Path(os.environ.get("NIB_TEST_BIN", Path(__file__).resolve().parents[1] / "target/debug/nib")).resolve()


class FileCLI(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="nib-user-files-")
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve() / "workspace"
        self.home = self.root.parent / "home"
        self.root.mkdir()
        self.home.mkdir()
        self.env = {"HOME": str(self.home), "NIB_HOME": str(self.home / "nib"),
                    "CODEX_HOME": str(self.home / "codex"), "USERPROFILE": str(self.home)}
        self.target = self.root / "target"
        self.candidate = self.root / "candidate"
        self.target.write_bytes(b"first\nold\n")
        self.candidate.write_bytes(b"first\nnew\n\n")

    def args(self, *args):
        return [str(BIN), "files", str(self.root), *args]

    def invoke(self, *args):
        return subprocess.run(self.args(*args), cwd=self.home, env=self.env,
                              input="apply\nundo\n", capture_output=True, text=True, timeout=5)

    def tearDown(self):
        self.assertEqual(list(self.home.iterdir()), [])

    def test_read_preview_and_noninteractive_denial(self):
        page = self.invoke("read", "target", "2", "1")
        self.assertEqual(page.returncode, 0, page.stderr)
        self.assertEqual(json.loads(page.stdout), {"text": "old\n", "next_offset": None})
        preview = self.invoke("diff", "target", "candidate")
        self.assertEqual(preview.returncode, 0, preview.stderr)
        d = json.loads(preview.stdout)
        self.assertEqual((d["before_trailing_newlines"], d["after_trailing_newlines"]), (1, 2))
        self.assertIn("-old\n+new\n", d["diff"])
        denied = self.invoke("replace", "target", "candidate")
        self.assertNotEqual(denied.returncode, 0)
        self.assertIn("interactive terminal", denied.stderr)
        self.assertEqual(self.target.read_bytes(), b"first\nold\n")

    @unittest.skipUnless(os.name == "posix", "requires PTY")
    def test_confirmation_apply_and_rollback(self):
        self.target.chmod(0o640)
        self.dialog([(b"Type apply", b"cancel\n")], b"No change.")
        self.assertEqual(self.target.read_bytes(), b"first\nold\n")
        self.dialog([(b"Type apply", b"apply\n"), (b"Applied.", b"undo\n")], b"Restored.")
        self.assertEqual(self.target.read_bytes(), b"first\nold\n")
        self.assertEqual(self.target.stat().st_mode & 0o777, 0o640)
        self.dialog([(b"Type apply", b"apply\n"), (b"Applied.", b"keep\n")], b"Kept.")
        self.assertEqual(self.target.read_bytes(), b"first\nnew\n\n")
        self.assertEqual(self.target.stat().st_mode & 0o777, 0o640)
        self.assertEqual(self.candidate.read_bytes(), b"first\nnew\n\n")
        self.assertEqual(set(self.root.iterdir()), {self.target, self.candidate})

    @unittest.skipUnless(os.name == "posix", "requires PTY")
    def test_intervening_edit_and_candidate_snapshot(self):
        def change_target():
            self.target.write_text("external edit")
        self.dialog([(b"Type apply", b"apply\n", change_target)], b"target changed", success=False)
        self.assertEqual(self.target.read_text(), "external edit")
        self.target.write_text("old")
        def change_candidate():
            self.candidate.write_text("unapproved bytes")
        self.dialog([(b"Type apply", b"apply\n", change_candidate), (b"Applied.", b"keep\n")], b"Kept.")
        self.assertEqual(self.target.read_bytes(), b"first\nnew\n\n")
        self.dialog([(b"Type apply", b"apply\n"), (b"Applied.", b"undo\n", change_target)],
                    b"target changed", success=False)
        self.assertEqual(self.target.read_text(), "external edit")

    @unittest.skipUnless(os.name == "posix", "requires PTY")
    def test_path_rejection(self):
        outside = self.root.parent / "outside"
        outside.write_text("sentinel")
        (self.root / "link").symlink_to(outside)
        (self.root / "inside-link").symlink_to(self.target)
        os.link(self.target, self.root / "hardlink")
        self.dialog([], b"outside authorized workspace", args=("replace", "link", "candidate"), success=False)
        self.dialog([], b"must not be a symlink", args=("replace", "inside-link", "candidate"), success=False)
        self.dialog([], b"must not have hard links", success=False)
        self.dialog([], b"workspace-relative", args=("replace", "../outside", "candidate"), success=False)
        self.assertEqual(outside.read_text(), "sentinel")
        self.assertEqual(self.target.read_bytes(), b"first\nold\n")

    def dialog(self, exchanges, final, args=("replace", "target", "candidate"), success=True):
        import pty
        master, slave = pty.openpty()
        proc = subprocess.Popen(self.args(*args), cwd=self.home, env=self.env,
                                stdin=slave, stdout=slave, stderr=slave)
        os.close(slave)
        output = bytearray()
        deadline = time.monotonic() + 8
        def until(token):
            while token not in output:
                remaining = deadline - time.monotonic()
                self.assertGreater(remaining, 0, output)
                self.assertTrue(select.select([master], [], [], remaining)[0], output)
                try:
                    chunk = os.read(master, 65536)
                except OSError as error:
                    if error.errno == errno.EIO:
                        chunk = b""
                    else:
                        raise
                self.assertTrue(chunk, output)
                output.extend(chunk)
        try:
            for token, reply, *action in exchanges:
                until(token)
                if action:
                    action[0]()
                os.write(master, reply)
            until(final)
            self.assertEqual(proc.wait(timeout=5) == 0, success, output)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            os.close(master)


if __name__ == "__main__":
    unittest.main()
