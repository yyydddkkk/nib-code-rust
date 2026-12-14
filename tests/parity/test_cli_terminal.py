"""Offline macOS/Linux ask PTYs, pinned Zig tests/test_cli.py at 87d4578a."""
import json
import os
from pathlib import Path
import signal
import sys
import tempfile
import threading
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
from test_cli_release import BIN, TerminalAsk
from test_provider_streaming import KEY, MODEL, Mock, delta

CLEAR = b"\r\x1b[2K"


@unittest.skipUnless(sys.platform in ("darwin", "linux"), "requires canonical IUTF8")
class TerminalTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name).resolve()
        self.cwd = root / "project"
        self.cwd.mkdir()
        self.mock = Mock()
        self.addCleanup(self.mock.close)
        self.env = dict(PATH=os.defpath, HOME=str(root), NIB_HOME=str(root / "nib"),
                        CODEX_HOME=str(root / "codex"), TERM="dumb",
                        NIB_BASE_URL=f"http://127.0.0.1:{self.mock.server_port}/v1",
                        NIB_PROVIDER="chat_completions", NIB_API_KEY=KEY, NIB_MODEL=MODEL,
                        NO_PROXY="127.0.0.1", NIB_BACKGROUND_RUNS="off")

    def prompt(self):
        return TerminalAsk(self.cwd, self.env, clear_utf8=True)

    def check_restored(self, term):
        import termios
        self.assertEqual(termios.tcgetattr(term.master), term.initial)

    def check_requests(self, prompt, count):
        requests = self.mock.observed()
        self.assertFalse(self.mock.errors, self.mock.errors)
        self.assertEqual(len(requests), count)
        for request in requests:
            messages = request["body"]["messages"]
            self.assertEqual([m["content"] for m in messages if m["role"] == "user"], [prompt])

    def test_terminal_utf8_erase_and_restore(self):
        import termios

        def serve(h, _body, _attempt):
            h.begin()
            h.chunk(delta(content="mock answer"))
            h.finish_stream()

        self.mock.serve = serve
        for sig in (None, signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
            with self.subTest(sig=sig), self.prompt() as term:
                term.until(b"nib > ")
                enabled = term.initial.copy()
                enabled[0] |= term.iutf8
                self.assertEqual(termios.tcgetattr(term.master), enabled)
                term.send("中文错".encode() + b"\x7f" + "测试🙂".encode() + b"\x7f")
                if sig is None:
                    term.send(b" again\n")
                    self.assertEqual(term.finish(0), b"mock answer\n")
                else:
                    term.child.send_signal(sig)
                    self.assertEqual(term.finish(-sig), b"")
                self.check_restored(term)
                self.assertNotIn(CLEAR, term.screen)
        self.check_requests("中文测试 again", 1)

    def test_prompt_local_exits(self):
        for text, code in [(b" \n", 0), (b"\x04", 0), (b"bad\xff\n", 1)]:
            with self.subTest(text=text), self.prompt() as term:
                term.until(b"nib > ")
                term.send(text)
                self.assertEqual(term.finish(code), b"")
                self.check_restored(term)
                self.assertTrue(term.screen.endswith(b"\n"), term.screen)
                self.assertEqual(b"nib: Prompt is not valid UTF-8" in term.screen, bool(code))
                self.assertNotIn(CLEAR, term.screen)
        self.assertEqual(self.mock.observed(), [])

    def run_script(self, sig=None):
        # Release the first response only once the PTY has shown the waiting
        # phase. Cancellation must interrupt the Run, not a mock HTTP delay.
        ready = threading.Event()
        self.addCleanup(ready.set)
        self.env["TERM"] = "xterm-256color"

        def serve(h, body, _attempt):
            h.begin()
            if any(m["role"] == "tool" for m in body["messages"]):
                h.chunk(delta(content="Final answer.\n"))
                h.finish_stream()
                return
            if not ready.wait(10):
                raise AssertionError("waiting phase not observed")
            h.chunk(delta(content="intermediate model text"))
            delay = 60000 if sig else 600
            code = f'await tools.sleep({delay}); console.log("hidden output"); 42'
            h.chunk(delta(tool_calls=[{"index": 0, "id": "c1", "function": {
                "name": "run", "arguments": json.dumps({"code": code})}}]))
            h.finish_stream("tool_calls")

        self.mock.serve = serve
        with self.prompt() as term:
            term.until(b"nib > ")
            term.send(b"count it once\n")
            term.until(b"Waiting for model")
            self.check_restored(term)
            ready.set()
            term.until(b"Running script")
            if sig:
                term.child.send_signal(sig)
                self.assertEqual(term.finish(1), b"")
                self.assertIn(CLEAR + b"nib:", term.screen)
                self.assertIn(b"cancel", term.screen.lower())
            else:
                self.assertEqual(term.finish(0), b"Final answer.\n")
                self.assertTrue(term.screen.endswith(CLEAR), term.screen)
                tool = self.mock.observed()[1]["body"]["messages"]
                self.assertTrue(any(m["role"] == "tool" and "hidden output" in m["content"]
                                    for m in tool))
            self.check_restored(term)
            for hidden in (b"intermediate model text", b"hidden output", b"turn:", b"Final answer."):
                self.assertNotIn(hidden, term.screen)
        self.check_requests("count it once", 1 if sig else 2)

    def test_terminal_ask_status_and_final_answer(self):
        self.run_script()

    def test_shared_terminal_clears_before_answer(self):
        # A separate stdout pipe cannot establish ordering relative to stderr.
        import pty
        import select
        import subprocess
        import termios
        import time

        ready = threading.Event()
        self.addCleanup(ready.set)

        def serve(h, _body, _attempt):
            h.begin()
            h.chunk(delta(content="One line"))
            if not ready.wait(10):
                raise AssertionError("response phase not observed")
            h.finish_stream()

        self.mock.serve = serve
        self.env["TERM"] = "xterm"
        master, slave = pty.openpty()
        self.addCleanup(os.close, master)
        self.addCleanup(os.close, slave)
        attrs = termios.tcgetattr(slave)
        attrs[0] |= getattr(termios, "IUTF8", 0x4000)
        attrs[1] &= ~termios.OPOST  # Observe the exact LF count.
        termios.tcsetattr(slave, termios.TCSANOW, attrs)
        child = subprocess.Popen([str(BIN), "ask"], cwd=self.cwd, env=self.env,
                                 stdin=slave, stderr=slave, stdout=slave)
        self.addCleanup(child.wait, timeout=5)
        self.addCleanup(child.kill)
        os.write(master, b"one line\n")
        screen = bytearray()
        deadline = time.monotonic() + 8
        while b"Preparing response" not in screen:
            remaining = deadline - time.monotonic()
            self.assertGreater(remaining, 0, screen)
            self.assertTrue(select.select([master], [], [], remaining)[0], screen)
            screen.extend(os.read(master, 8192))
        ready.set()
        self.assertEqual(child.wait(timeout=5), 0)
        while select.select([master], [], [], 0)[0]:
            screen.extend(os.read(master, 8192))
        self.assertTrue(screen.endswith(CLEAR + b"One line\n"), screen)
        self.assertEqual(screen.count(b"One line"), 1)
        self.assertEqual(termios.tcgetattr(slave), attrs)
        self.check_requests("one line", 1)

    def test_cancel_running_script(self):
        self.run_script(signal.SIGINT)

    def test_terminate_running_script(self):
        self.run_script(signal.SIGTERM)


if __name__ == "__main__":
    unittest.main(verbosity=2)
