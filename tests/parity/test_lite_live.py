"""Real per-Turn Lite workers, with a loopback provider and isolated state."""
import json
import os
from pathlib import Path
import select
import signal
import subprocess
import sys
import time
import unittest

if os.name == "posix":
    import fcntl
    import pty
    import struct
    import termios

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import test_loop


class Lite(unittest.TestCase):
    setUp = test_loop.LoopTest.setUp
    tearDown = test_loop.LoopTest.tearDown
    invoke = test_loop.LoopTest.invoke

    def test_live_pipes_require_explicit_flag_and_reuse_one_session(self):
        self.replies.extend([test_loop.run_call('console.log("saved only"); 42'),
                             test_loop.answer("first answer"), test_loop.answer("second answer")])
        offline = self.invoke("--lite", text="not a live request\n")
        self.assertNotEqual(offline.returncode, 0)
        self.assertEqual(self.requests, [])
        result = self.invoke("--lite", "--live", text="first\nsecond\n/status\n/run 1\n/quit\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stderr, "")
        self.assertIn("first answer", result.stdout)
        self.assertIn("second answer", result.stdout)
        self.assertEqual(result.stdout.count("saved only"), 1)
        self.assertEqual(len(self.requests), 3)
        self.assertEqual([m["content"] for m in self.requests[-1][2]["messages"]
                          if m["role"] == "user"], ["first", "second"])
        log, = (Path(self.env["NIB_HOME"]) / "sessions").glob("*.jsonl")
        self.assertIn(log.stem, result.stdout)
        version = self.invoke("--version").stdout.strip().removeprefix("nib ")
        build = json.loads(log.read_text().splitlines()[0])["nib_version"]
        self.assertEqual(build.split("+")[0], version)
        if "+" in build:
            self.assertRegex(build.split("+")[1], r"^[0-9a-f]{4,64}$")
        self.replies.append(test_loop.answer("third answer"))
        resumed = self.invoke("--lite", "--live", "--resume", log.stem, text="third\n/quit\n")
        self.assertEqual(resumed.returncode, 0, resumed.stderr)
        self.assertIn("third answer", resumed.stdout)
        self.assertEqual(self.requests[-1][2]["messages"][-2]["content"], "second answer")

    def test_status_help_and_new_are_local(self):
        result = self.invoke("--lite", "--live", text="/help\n/status\n/new\n/quit\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Model: mock", result.stdout)
        self.assertIn("/run N", result.stdout)
        self.assertEqual(self.requests, [])
        self.assertFalse((Path(self.env["NIB_HOME"]) / "sessions").exists())

    def test_failed_script_detail_only_on_explicit_inspection(self):
        self.replies.extend([test_loop.run_call('console.log("private fixture"); throw Error("oops")'),
                             test_loop.answer("recovered")])
        result = self.invoke("--lite", "--live", text="question\n/run 1\n/quit\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        before, after = result.stdout.split("Run 1 output")
        self.assertIn("Run 1 · failed", before)
        self.assertIn("Error: oops", before)
        self.assertNotIn("private fixture", before)
        self.assertIn("private fixture", after)
        self.assertEqual(len(self.requests), 2)

    def open_terminal(self):
        self.master, self.slave = pty.openpty()
        self.addCleanup(os.close, self.master)
        self.addCleanup(os.close, self.slave)
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
        self.before = termios.tcgetattr(self.slave)
        self.process = subprocess.Popen([test_loop.BIN, "--lite"], cwd=self.cwd,
            env=dict(self.env, TERM="xterm-256color"), stdin=self.slave,
            stdout=self.slave, stderr=self.slave)
        def cleanup():
            if self.process.poll() is None:
                self.process.terminate()
                self.process.wait(timeout=6)
        self.addCleanup(cleanup)
        self.buf = b""
        self.until("nib > ")

    def until(self, marker):
        marker = marker.encode()
        end = time.monotonic() + 8
        while marker not in self.buf:
            delay = max(0, end - time.monotonic())
            if not select.select([self.master], [], [], delay)[0]:
                self.fail(f"missing {marker!r}: {self.buf[-500:]!r}")
            self.buf += os.read(self.master, 65536)
        before, self.buf = self.buf.split(marker, 1)
        return before

    @unittest.skipUnless(os.name == "posix", "PTY")
    def test_terminal_edit_and_cancel_then_another_prompt(self):
        self.replies.extend([test_loop.run_call("await tools.sleep(60000)"),
                             test_loop.answer("after cancel")])
        self.open_terminal()
        os.write(self.master, "你坏\x7f好\r".encode())
        self.until("Running script...")
        self.assertEqual(self.requests[0][2]["messages"][-1]["content"], "你好")
        os.write(self.master, b"\x03")
        self.assertIn(b"Canceled", self.until("nib > "))
        os.write(self.master, b"continue\r")
        self.assertIn(b"after cancel", self.until("nib > "))
        os.write(self.master, b"/quit\r")
        self.assertEqual(self.process.wait(timeout=5), 0)
        self.assertEqual(termios.tcgetattr(self.slave), self.before)

    @unittest.skipUnless(os.name == "posix", "PTY")
    def test_idle_control_c_restores_terminal(self):
        self.open_terminal()
        os.write(self.master, b"\x03")
        self.assertEqual(self.process.wait(timeout=5), -signal.SIGINT)
        self.assertEqual(termios.tcgetattr(self.slave), self.before)
        self.assertEqual(self.requests, [])


if __name__ == "__main__":
    unittest.main()
