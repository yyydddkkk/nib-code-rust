"""Offline file service parity cases via the Rust library integration driver.

The driver supplies Run/Turn boundaries only. It does not simulate JS, Session
logs, TUI or child delivery. Those assertions need their owning slices.
"""
import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import tempfile
import threading
import unittest

ROOT = Path(__file__).resolve().parents[2]
DRIVER = Path(os.environ.get("NIB_FILE_TEST_BIN", ROOT / "target/debug/examples/file_workflows"))


class Driver:
    def __init__(self, root, state, denied=()):
        self.process = subprocess.Popen(
            [str(DRIVER), str(root), str(state), *map(str, denied)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
        )

    def request(self, op, **args):
        self.process.stdin.write(json.dumps(dict(op=op, **args)) + "\n")
        self.process.stdin.flush()
        return json.loads(self.process.stdout.readline())

    def call(self, op, **args):
        result = self.request(op, **args)
        assert "ok" in result, result
        return result["ok"]

    def close(self):
        self.process.stdin.close()
        self.process.wait(timeout=10)
        self.process.stdout.close()
        assert self.process.returncode == 0


class FileTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="nib-files-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve() / "workspace"
        self.root.mkdir()
        self.state = self.root.parent / "state"
        self.driver = self.start()

    def start(self):
        driver = Driver(self.root, self.state, ["private"])
        self.addCleanup(driver.close)
        return driver

    def test_pagination_and_tail(self):
        content = "one\r\n" + "蓝" * 7000 + "\n\nlast"
        p = self.root / "text"
        p.write_bytes(content.encode())
        parts = []
        offset = 1
        while offset is not None:
            page = self.driver.call("read", path="text", offset=offset, limit=1)
            parts.append(page["text"])
            offset = page["next_offset"]
        self.assertEqual("".join(parts), content)
        self.assertEqual(self.driver.call("read", path="text", tail=2),
                         {"text": "\nlast", "next_offset": None})
        self.assertEqual(self.driver.call("read", path="text", limit=0),
                         {"text": "", "next_offset": 1})
        self.assertEqual(self.driver.call("read", path="text", offset=20),
                         {"text": "", "next_offset": None})
        self.assertIn("tail cannot be combined", self.driver.request(
            "read", path="text", tail=1, offset=1)["error"])
        p.write_bytes(b"")
        self.assertEqual(self.driver.call("read", path="text", tail=1),
                         {"text": "", "next_offset": None})

    def test_size_boundary(self):
        p = self.root / "large"
        with p.open("wb") as f:
            f.write(b"first\n")
            f.truncate(16 * 1024 * 1024 + 1)
        self.assertEqual(self.driver.call("read", path="large", limit=1),
                         {"text": "first\n", "next_offset": 2})
        with p.open("ab") as f:
            f.write(b"x")
        self.assertIn("StreamTooLong", self.driver.request("read", path="large", limit=1)["error"])

    def test_write_warns_once_after_an_incomplete_read(self):
        p = self.root / "long.txt"
        p.write_text("first\n" + "other\n" * 2000)
        page = self.driver.call("read", path="long.txt")
        self.assertEqual(page["next_offset"], 2001)
        self.assertEqual(len(page["text"].split("\n")), 2001)
        result = self.driver.call("write", path="./long.txt", content="replacement\n")
        self.assertEqual(result["bytes"], 12)
        self.assertIn("not fully read", result["warning"])
        self.assertEqual(self.driver.call("write", path="long.txt", content="another replacement\n"), {"bytes": 20})
        self.assertEqual(p.read_bytes(), b"another replacement\n")

    def test_write_only_warns_for_incomplete_coverage_in_its_own_run(self):
        p = self.root / "long.txt"
        original = "first\n" + "other\n" * 2000
        p.write_text(original)
        tail = self.driver.call("read", path="long.txt", offset=2001)
        head = self.driver.call("read", path="long.txt")
        self.driver.call("read", path="long.txt", limit=1)
        self.assertNotIn("warning", self.driver.call("write", path="long.txt",
                         content=head["text"] + tail["text"] + "end\n"))
        self.assertEqual(p.read_text(), original + "end\n")
        self.driver.call("read", path="long.txt", offset=2001)
        self.assertEqual(self.driver.call("edit", path="long.txt", old_text="first", new_text="edited"),
                         {"replaced": 1})
        self.driver.call("read", path="long.txt")
        self.driver.call("run")
        self.assertNotIn("warning", self.driver.call("write", path="long.txt", content="deliberate"))
        self.assertEqual(p.read_text(), "deliberate")

    def test_stale_write_and_observation_survives_run_boundaries(self):
        p = self.root / "observed"
        p.write_text("before\n")
        self.driver.call("read", path="observed")
        self.driver.call("run")
        timestamp = p.stat()
        p.write_text("others\n")
        os.utime(p, ns=(timestamp.st_atime_ns, timestamp.st_mtime_ns + 1000000000))
        self.assertIn("changed since", self.driver.request("write", path="observed", content="stale")["error"])
        self.assertEqual(self.driver.call("read", path="./observed")["text"], "others\n")
        self.start().call("write", path="observed", content="child\n")
        self.assertIn("changed since", self.driver.request("write", path="observed", content="stale")["error"])
        self.driver.call("read", path="observed")
        self.driver.call("write", path="observed", content="fresh")
        self.assertEqual(p.read_text(), "fresh")

    @unittest.skipUnless(os.name == "posix", "POSIX permissions and links")
    def test_unseen_write_permissions_symlinks_and_hardlinks(self):
        p = self.root / "target"
        p.write_text("original\n")
        p.chmod(0o751)
        inode = p.stat().st_ino
        os.link(p, self.root / "hardlink")
        (self.root / "symlink").symlink_to("target")
        self.driver.call("write", path="symlink", content="replacement\n")
        self.driver.call("edit", path="symlink", old_text="replacement", new_text="edited")
        self.driver.call("write", path="nested/new", content="created\n")
        self.assertEqual(p.read_text(), "edited\n")
        self.assertEqual(stat.S_IMODE(p.stat().st_mode), 0o751)
        self.assertNotEqual(p.stat().st_ino, inode)
        self.assertEqual((self.root / "hardlink").read_text(), "original\n")
        self.assertEqual((self.root / "hardlink").stat().st_ino, inode)
        self.assertTrue((self.root / "symlink").is_symlink())
        self.assertEqual((self.root / "nested/new").read_text(), "created\n")
        self.assertFalse(list(self.root.rglob(".nib-*")))

    @unittest.skipUnless(os.name == "posix", "POSIX symlinks and lock names")
    def test_cross_process_edits_coordinate_aliases_and_symlinks(self):
        (self.root / "sub").mkdir()
        (self.root / "link").symlink_to("shared")
        (self.root / "directory-link").symlink_to("sub", target_is_directory=True)
        paths = ["shared", "./sub/../shared", "link", "directory-link/../shared"]
        markers = [f"<worker-{i}>" for i in range(4)]
        original = "\n".join(markers * 2) + "\n"
        target = self.root / "shared"
        target.write_text(original)
        barrier = threading.Barrier(4)
        errors = []
        def work(driver, i):
            try:
                barrier.wait(timeout=5)
                for j in range(150):
                    result = driver.call("edit", path=paths[i], old_text=markers[i],
                                         new_text=markers[i] + f"[addition-{i}-{j}]", all=True)
                    assert result == {"replaced": 2}, result
            except Exception as e:
                errors.append(e)
        threads = [threading.Thread(target=work, args=(self.start(), i)) for i in range(4)]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join(timeout=30)
            self.assertFalse(thread.is_alive())
        self.assertFalse(errors, errors)
        expected = original
        for i, marker in enumerate(markers):
            for j in range(150):
                addition = f"[addition-{i}-{j}]"
                self.assertEqual(target.read_text().count(addition), 2)
                expected = expected.replace(marker, marker + addition)
        self.assertEqual(target.read_text(), expected)
        self.assertTrue((self.root / "link").is_symlink())
        self.assertEqual([p.name for p in (self.state / "locks").iterdir()],
                         [hashlib.sha256(os.fsencode(target)).hexdigest()])
        self.assertFalse(list(self.root.glob(".nib-*")))

    def test_atomic_replace_never_exposes_partial_bytes(self):
        p = self.root / "atomic"
        a, b = "a" * 98304, "b" * 131072
        p.write_text(a)
        observations, failures = set(), []
        stop = threading.Event()
        def reader():
            while not stop.is_set():
                data = p.read_bytes()
                if data not in {a.encode(), b.encode()}:
                    failures.append(len(data))
                    return
                observations.add(len(data))
        thread = threading.Thread(target=reader)
        thread.start()
        try:
            for i in range(100):
                self.driver.call("write", path="atomic", content=a if i % 2 else b)
        finally:
            stop.set()
            thread.join(timeout=5)
        self.assertFalse(thread.is_alive())
        self.assertEqual(failures, [])
        self.assertEqual(observations, {len(a), len(b)})
        self.assertFalse(list(self.root.glob(".nib-*")))

    def test_search_and_boundaries(self):
        (self.root / ".gitignore").write_text("*.skip\n!keep.skip\n")
        (self.root / "a.skip").write_text("needle")
        (self.root / "keep.skip").write_text("before\n蓝 needle\nafter\n")
        (self.root / "b.txt").write_text("x" * 600 + "needle" + "蓝" * 200)
        (self.root / "binary.txt").write_bytes(b"\0needle")
        (self.root / "private").write_text("fixture")
        (self.root / "sub").mkdir()
        (self.root / "sub" / "z.txt").write_text("NEEDLE")
        (self.root.parent / "outside").write_text("outside")
        (self.root / "link").symlink_to(self.root.parent / "outside")
        self.assertEqual(self.driver.call("glob", pattern="*.{txt,skip}")["paths"],
                         ["b.txt", "binary.txt", "keep.skip", "sub/z.txt"])
        self.assertEqual(self.driver.call("glob", pattern="**/*.txt", limit=1),
                         {"paths": ["b.txt"], "truncated": True})
        result = self.driver.call("grep", pattern="needle", ignore_case=True, context=1)
        self.assertEqual([m["path"] for m in result["matches"]], ["b.txt", "keep.skip", "sub/z.txt"])
        self.assertEqual(result["matches"][0]["column"], 601)
        self.assertLessEqual(len(result["matches"][0]["text"].encode()), 500)
        self.assertIn("needle", result["matches"][0]["text"])
        self.assertEqual(result["matches"][1]["column"], 5)
        self.assertEqual(result["matches"][1]["before"], ["before"])
        self.assertEqual(result["matches"][1]["after"], ["after"])
        for path in ["../outside", "link", "private", str(self.state)]:
            self.assertIn("error", self.driver.request("read", path=path))
            self.assertIn("error", self.driver.request("write", path=path, content="no"))
        self.driver.call("run", path="sub")
        self.assertEqual(self.driver.call("read", path="z.txt")["text"], "NEEDLE")
        self.assertIn("error", self.driver.request("run", path="../../"))

    def test_exact_edit_and_attribution(self):
        p = self.root / "a"
        p.write_text("first\nold\nlast\n")
        self.driver.call("edit", path="a", old_text="old", new_text="new")
        p.write_text("external\nnew\nlast\n")
        self.driver.call("edit", path="a", old_text="new", new_text="old")
        self.driver.call("write", path="empty", content="")
        self.driver.call("edit", path="a", old_text="old", new_text="old")
        self.assertIn("closest line: L2", self.driver.request(
            "edit", path="a", old_text="old\nmissing", new_text="x")["error"])
        changes = self.driver.call("changes")
        self.assertEqual([(c["path"], c["added"], c["removed"], c["created"]) for c in changes],
                         [("a", 2, 2, False), ("empty", 0, 0, True)])
        self.assertNotIn("+external", changes[0]["diff"])
        self.assertIn("-old\n+new", changes[0]["diff"])
        self.assertEqual(self.driver.call("changes"), [])

    def test_undo_files_and_conflict(self):
        a, binary = self.root / "a", self.root / "二进制"
        a.write_text("old")
        binary.write_bytes(b"\0\xff\x80before")
        self.driver.call("begin")
        self.driver.call("edit", path="a", old_text="old", new_text="first")
        self.driver.call("run")
        self.driver.call("write", path="a", content="last")
        self.driver.call("write", path="新目录/中文.txt", content="created")
        self.driver.call("write", path="二进制", content="replaced")
        self.driver.call("finish")
        self.driver.call("begin")
        self.driver.call("write", path="a", content="second")
        self.driver.call("finish")
        snapshots = list(self.state.rglob("*.before"))
        self.assertEqual(len(snapshots), 3)
        if os.name == "posix":
            self.assertTrue(all(stat.S_IMODE(p.stat().st_mode) == 0o600 for p in snapshots))
        self.assertEqual(self.driver.call("undo")["restored"], [str(a)])
        self.assertEqual(a.read_text(), "last")
        a.write_text("external")
        result = self.driver.call("undo")
        self.assertEqual(result["skipped"], [str(a)])
        self.assertIn("no files changed", result["reason"])
        self.assertEqual(binary.read_text(), "replaced")
        self.assertTrue((self.root / "新目录/中文.txt").exists())
        a.write_text("last")
        result = self.driver.call("undo")
        self.assertEqual(result["deleted"], [str(self.root / "新目录/中文.txt")])
        self.assertEqual(a.read_text(), "old")
        self.assertEqual(binary.read_bytes(), b"\0\xff\x80before")
        self.assertIn("Nothing to undo", self.driver.call("undo")["reason"])
        self.assertFalse(list(self.state.rglob("*.before")))

    def test_undo_large_original_does_not_block_write(self):
        p = self.root / "large"
        with p.open("wb") as f:
            f.truncate(16 * 1024 * 1024 + 2)
        self.driver.call("begin")
        self.assertEqual(self.driver.call("write", path="large", content="small"), {"bytes": 5})
        self.driver.call("finish")
        self.assertIn("undo snapshot could not be read or saved", self.driver.call("undo")["reason"])
        self.assertEqual(p.read_text(), "small")


if __name__ == "__main__":
    unittest.main()
