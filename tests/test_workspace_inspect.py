"""Offline example checks; deliberately not a Zig CLI parity gate."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
BIN = ROOT / "target/debug/examples/workspace_inspect"


class InspectionTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="nib-inspect-")
        self.addCleanup(temp.cleanup)
        self.tmp = Path(temp.name).resolve()
        self.root = self.tmp / "workspace"
        self.root.mkdir()
        self.home = self.tmp / "home"
        self.home.mkdir()
        self.env = {"HOME": str(self.home), "USERPROFILE": str(self.home),
                    "NIB_HOME": str(self.home / "nib"),
                    "CODEX_HOME": str(self.home / "codex"),
                    "XDG_CONFIG_HOME": str(self.home / "config"),
                    "XDG_DATA_HOME": str(self.home / "data")}

    def invoke(self, *args, root=None):
        return subprocess.run([str(BIN), str(self.root if root is None else root), *args],
                              cwd=self.home, env=self.env, stdin=subprocess.DEVNULL,
                              capture_output=True, text=True, timeout=5)

    def ok(self, *args):
        result = self.invoke(*args)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stderr, "")
        self.assertEqual(list(self.home.iterdir()), [])
        return json.loads(result.stdout)

    def error(self, *args, root=None):
        result = self.invoke(*args, root=root)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")
        self.assertEqual(list(self.home.iterdir()), [])
        return json.loads(result.stderr)["error"]

    def test_pagination_tail_and_exact_text(self):
        content = "one\r\n蓝\n\nlast"
        p = self.root / "a"
        p.write_bytes(content.encode())
        self.assertEqual(self.ok("read", "a"), {"text": content, "next_offset": None})
        self.assertEqual(self.ok("read", "a", "2", "2"), {"text": "蓝\n\n", "next_offset": 4})
        self.assertEqual(self.ok("tail", "a", "2"), {"text": "\nlast", "next_offset": None})
        self.assertEqual(self.ok("read", "a", "99", "1"), {"text": "", "next_offset": None})
        self.assertEqual(p.read_bytes(), content.encode())
        self.assertEqual(list(self.root.iterdir()), [p])

    def test_preview_context_identity_and_no_mutation(self):
        before, after = self.root / "before", self.root / "after"
        old, new = b"first\nold\nlast\n", b"first\nnew\nlast\n"
        before.write_bytes(old)
        after.write_bytes(new)
        versions = [(p.stat().st_ino, p.stat().st_mtime_ns) for p in (before, after)]
        self.assertEqual(self.ok("diff", "before", "after"), {
            "identical": False, "before_trailing_newlines": 1, "after_trailing_newlines": 1,
            "added": 1, "removed": 1, "diff": " first\n-old\n+new\n last\n"})
        same = self.ok("diff", "before", "before")
        self.assertTrue(same["identical"])
        self.assertEqual((same["added"], same["removed"], same["diff"]), (0, 0, ""))
        self.assertEqual((before.read_bytes(), after.read_bytes()), (old, new))
        self.assertEqual([(p.stat().st_ino, p.stat().st_mtime_ns) for p in (before, after)], versions)
        self.assertEqual(set(self.root.iterdir()), {before, after})
        after.write_bytes(old + b"\n")
        newline_only = self.ok("diff", "before", "after")
        self.assertFalse(newline_only["identical"])
        self.assertEqual((newline_only["before_trailing_newlines"], newline_only["after_trailing_newlines"]), (1, 2))

    def test_bounds_and_terminal_controls(self):
        before, after = self.root / "before", self.root / "after"
        before.write_text("")
        after.write_text("new\n" * 300)
        result = self.ok("diff", "before", "after")
        self.assertEqual(result["added"], 300)
        self.assertEqual(result["diff"].count("+new\n"), 200)
        self.assertTrue(result["diff"].endswith("… 100 more lines\n"))
        after.write_text("蓝" * 30000)
        result = self.ok("diff", "before", "after")
        self.assertLessEqual(len(result["diff"].encode()), 32768)
        self.assertIn("…", result["diff"])
        after.write_text("\x1b[31m\x7f\x9b\n")
        result = self.invoke("diff", "before", "after")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("\x1b", result.stdout)
        self.assertNotIn("\x7f", result.stdout)
        self.assertNotIn("\x9b", result.stdout)
        self.assertEqual(json.loads(result.stdout)["diff"], "+\x1b[31m\x7f\x9b\n")
        after.write_bytes(b"x" * (256 * 1024))
        self.assertEqual(len(self.ok("read", "after")["text"]), 256 * 1024)
        after.write_bytes(b"x" * (256 * 1024 + 1))
        self.assertIn("StreamTooLong", self.error("read", "after"))
        self.assertIn("StreamTooLong", self.error("diff", "before", "after"))

    def test_rejects_invalid_requests_and_outside_paths(self):
        outside = self.tmp / "outside"
        outside.write_text("outside sentinel")
        (self.root / "a").write_text("inside")
        (self.root / "binary").write_bytes(b"a\0b")
        (self.root / "invalid").write_bytes(b"\xff")
        (self.root / "directory").mkdir()
        if os.name == "posix":
            (self.root / "link").symlink_to(outside)
            os.mkfifo(self.root / "fifo")
            self.assertIn("outside authorized workspace", self.error("read", "link"))
            self.assertIn("not a regular file", self.error("read", "fifo"))
            self.assertIn("outside authorized workspace", self.error("diff", "a", "link"))
        for file in ("../outside", str(outside), "a/../a"):
            self.assertIn("workspace-relative", self.error("read", file))
        for file in ("binary", "invalid"):
            self.assertIn("UTF-8 text", self.error("read", file))
            self.assertIn("UTF-8 text", self.error("diff", file, "a"))
        self.assertIn("not a regular file", self.error("read", "directory"))
        self.assertIn("file not found", self.error("read", "missing"))
        for args in (("read", "a", "0", "1"), ("read", "a", "1", "0"),
                     ("read", "a", "1", "2001"), ("tail", "a", "0"),
                     ("tail", "a", "2001"), ("read", "a", "no", "1"),
                     ("write", "a", "changed"), ("diff", "a"), ("read", "a", "extra")):
            self.error(*args)
        self.assertIn("absolute workspace", self.error("read", "a", root="."))
        self.assertEqual((self.root / "a").read_text(), "inside")
        self.assertEqual(outside.read_text(), "outside sentinel")


if __name__ == "__main__":
    unittest.main()
