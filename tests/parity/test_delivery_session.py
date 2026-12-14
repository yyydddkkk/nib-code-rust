"""Run only locally built binaries in a disposable managed installation.

This checks continuity across two builds of the same package version; it does
not claim cross-version migration or verify downloaded code.
"""
import json
import select
from pathlib import Path
import platform
import subprocess
import sys
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tests"))
sys.path.insert(0, str(ROOT / "scripts"))
import install_release
import package_release
import test_loop


@unittest.skipUnless(sys.platform in ("darwin", "linux"), "POSIX live replacement")
class DeliverySession(unittest.TestCase):
    setUp = test_loop.LoopTest.setUp
    tearDown = test_loop.LoopTest.tearDown

    def test_replace_during_session_and_replay_after_rollback(self):
        version = tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]["version"]
        home = Path(self.env["NIB_HOME"])
        self.env.update(NIB_RECORD="on", CODEX_HOME=str(self.tmp / "codex"))
        destination = self.tmp / "private bin"
        destination.mkdir()
        original = self.tmp / "original"
        replacement = self.tmp / "replacement"
        for profile, folder in (("debug", original), ("release", replacement)):
            binary = ROOT / "target" / profile / "nib"
            package_release.package(binary, folder, platform.system(), platform.machine(), version)
        installed = install_release.install(original, destination, version)
        old = installed.stat()
        fixture = self.cwd / "proof"
        fixture.write_text("persisted evidence")
        self.replies.extend([
            test_loop.run_call('console.log((await tools.read({path:"proof"})).text)'),
            test_loop.answer("first answer"), test_loop.answer("second answer"),
            test_loop.answer("third answer")])
        with subprocess.Popen([installed], cwd=self.cwd, env=self.env, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as worker:
            try:
                worker.stdin.write("first prompt\n")
                worker.stdin.flush()
                self.assertTrue(select.select([worker.stdout], [], [], 15)[0])
                self.assertEqual(worker.stdout.readline(), "first answer\n")
                install_release.install(replacement, destination, version, "update")
                self.assertNotEqual(installed.stat().st_ino, old.st_ino)
                self.assertIsNone(worker.poll())
                out, err = worker.communicate("second prompt\n/quit\n", timeout=15)
                self.assertEqual(worker.returncode, 0, err)
                self.assertEqual(out, "second answer\n")
            finally:
                if worker.poll() is None:
                    worker.kill()

        log, = (home / "sessions").glob("?" * 32 + ".jsonl")
        before = log.read_bytes()
        def invoke(*args):
            result = subprocess.run([installed, *args], cwd=self.cwd, env=self.env,
                                    capture_output=True, text=True, timeout=15)
            self.assertEqual(result.returncode, 0, result.stderr)
            return result.stdout

        self.assertEqual(invoke("--version").strip(), f"nib {version}")
        self.assertEqual(invoke("ask", "--resume", log.stem, "third prompt"), "third answer\n")
        self.assertTrue(log.read_bytes().startswith(before))
        self.assertEqual([m["content"] for m in self.requests[-1][2]["messages"]
                          if m["role"] == "user"], ["first prompt", "second prompt", "third prompt"])
        fixture.unlink()
        install_release.install(None, destination, version, "rollback")
        self.assertEqual(installed.read_bytes(), (ROOT / "target/debug/nib").read_bytes())
        self.env.pop("NIB_API_KEY")
        self.env.pop("NIB_BASE_URL")
        before = log.read_bytes()
        report = json.loads(invoke("replay", log.stem, "--all", "--json"))
        self.assertEqual((report["matched"], report["total"]), (1, 1), report)
        self.assertIn("persisted evidence", report["reports"][0]["output"])
        self.assertEqual(log.read_bytes(), before)
        self.assertEqual(len(self.requests), 4)
        self.assertFalse(fixture.exists())


if __name__ == "__main__":
    unittest.main()
