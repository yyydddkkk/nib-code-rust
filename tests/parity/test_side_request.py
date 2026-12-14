"""Offline /btw parity with the pinned test_interjections.py side cases."""
import json
import os
from pathlib import Path
import select
import socket
import threading
import unittest

from test_tui import answer, fixture, run


def history(t):
    log, = (Path(t.env["NIB_HOME"]) / "sessions").glob("*.jsonl")
    return log.read_text()


def users(messages):
    return [m["content"] for m in messages if m["role"] == "user"]


class HeldReply:
    def __init__(self, text):
        self.text = text
        self.release = threading.Event()
        self.connection = None

    def __call__(self, handler):
        self.connection = handler.connection
        if self.release.wait(15):
            try:
                handler.respond(answer(self.text))
            except (BrokenPipeError, ConnectionResetError):
                pass

    def disconnected(self):
        if not select.select([self.connection], [], [], 0)[0]:
            return False
        try:
            return self.connection.recv(1, socket.MSG_PEEK) == b""
        except ConnectionResetError:
            return True


@unittest.skipUnless(os.name == "posix", "PTY fixtures require POSIX")
class SideRequestTest(unittest.TestCase):
    def test_side_request_during_model_wait(self):
        main = HeldReply("first-main-answer")
        details = "\n".join(f"side detail {i}" for i in range(24))
        side = answer(f"side-answer-start\n\n{details}\n\nside-answer-end")
        with fixture([main, side, answer("final-main-answer")], delivery="user") as (t, _, requests):
            try:
                t.send("main-question\r")
                t.wait(lambda: main.connection, "main request")
                t.send("/btw side-question\r")
                t.expect("side-answer-start")
                self.assertFalse(t.shown("side-answer-end"))
                self.assertEqual(requests[1]["messages"], [{"role": "user", "content": "side-question"}])
                self.assertEqual(requests[1].get("tools", []), [])
                self.assertEqual(requests[1]["model"], requests[0]["model"])
                t.send("\x1b[6~" * 5)
                t.expect("side-answer-end")
                self.assertFalse(t.shown("side-answer-start"))
                t.send("\x1b[5~" * 5)
                t.expect("side-answer-start")
                t.send("ordinary-interjection\r")
                t.expect("ordinary-interjection · queued")
                t.send("\x1b")
                t.wait(lambda: not t.shown("Side request"), "dismiss answer")
                self.assertFalse(main.disconnected())
                main.release.set()
                t.expect("final-main-answer")
                t.wait(lambda: not t.shown("· turn "), "Turn committed")
                self.assertEqual(users(requests[2]["messages"]), ["main-question", "ordinary-interjection"])
                self.assertNotIn("side-answer", json.dumps(requests[2]))
                self.assertNotIn("side-question", history(t))
                self.assertNotIn("side-answer", history(t))
                self.assertFalse(t.shown("Side request"))
            finally:
                main.release.set()

    def test_cancel_while_both_model_requests_are_waiting(self):
        main = HeldReply("main-survived")
        side = HeldReply("discarded-side")
        with fixture([main, side, answer("ordinary-result")]) as (t, _, requests):
            try:
                t.send("main-input\r")
                t.wait(lambda: main.connection, "main request")
                t.send("/btw discard-me\r")
                t.wait(lambda: side.connection, "side request")
                t.expect("Side request · Waiting for model")
                t.send("\x1b")
                t.wait(side.disconnected, "Esc closed the side provider connection")
                self.assertFalse(main.disconnected())
                main.release.set()
                t.expect("main-survived")
                t.wait(lambda: not t.shown("· turn "), "main Turn committed")
                t.send("ordinary-input\r")
                t.expect("ordinary-result")
                self.assertEqual(users(requests[2]["messages"]), ["main-input", "ordinary-input"])
                self.assertNotIn("discard-me", history(t))
                self.assertNotIn(b"discarded-side", t.read())
            finally:
                main.release.set()
                side.release.set()

    def test_cancel_side_request_during_run(self):
        # Gate an actual Run on the existing loopback tools.llm fixture.
        code = 'console.log((await tools.llm({prompt:"run-gate"})).text)'
        gate = HeldReply("run-result")
        side = HeldReply("canceled-side-answer")
        followup = HeldReply("main-run-finished")
        with fixture([run(code, "main"), gate, side, followup, answer("next-result")]) as (t, _, requests):
            try:
                t.send("run-question\r")
                t.wait(lambda: gate.connection, "main Run started")
                t.send("/btw cancel-this-question\r")
                t.wait(lambda: side.connection, "side request during Run")
                t.expect("Side request · Waiting for model")
                t.send("\x1b")
                t.wait(side.disconnected, "Esc closed only the side connection")
                self.assertFalse(gate.disconnected())
                gate.release.set()
                t.wait(lambda: followup.connection, "main Run continued")
                self.assertTrue(any("run-result" in m["content"] for m in requests[3]["messages"]
                                    if m["role"] == "tool"))
                side.release.set()
                followup.release.set()
                t.expect("main-run-finished")
                t.wait(lambda: not t.shown("· turn "), "Turn committed")
                self.assertNotIn("cancel-this-question", history(t))
                self.assertEqual(users(requests[3]["messages"]), ["run-question"])
                t.send("\x1b[A")
                t.wait(lambda: "run-question" in t.rows()[-2], "editor history skipped /btw")
                t.send("\x15next-input\r")
                t.expect("next-result")
                self.assertEqual(users(requests[4]["messages"]), ["run-question", "next-input"])
                self.assertNotIn(b"canceled-side-answer", t.read())
            finally:
                gate.release.set()
                side.release.set()
                followup.release.set()

    def test_snapshot_rejects_tools_and_allows_another_side_request(self):
        routes = []
        attempt = run('await tools.write({path:"unexpected",content:"bad"})', "side")
        with fixture([attempt, answer("second-side")], configured=True, routes=routes) as (t, root, requests):
            # The provider was resolved at startup. New requests must not reread these files.
            home = Path(t.env["NIB_HOME"])
            (home / "config.toml").write_text("invalid [")
            (home / "auth.json").unlink()
            t.send("/btw first\r")
            t.expect("Side request failed")
            self.assertFalse((root / "unexpected").exists())
            t.send("\x1b")
            t.wait(lambda: not t.shown("Side request"), "dismiss failure")
            t.send("/btw second\r")
            t.expect("second-side")
            self.assertEqual(len(requests), 2)
            self.assertEqual(requests[1]["messages"], [{"role": "user", "content": "second"}])
            self.assertEqual(routes[1][1], "Bearer stored-test-only")
            self.assertNotIn("second-side", history(t))

    def test_quit_joins_pending_side_worker(self):
        side = HeldReply("never-displayed")
        with fixture([side]) as (t, _, _):
            try:
                t.send("/btw waiting\r")
                t.wait(lambda: side.connection, "side request")
                t.quit()
                self.assertEqual(t.child.returncode, 0)
                self.assertTrue(side.disconnected())
            finally:
                side.release.set()


if __name__ == "__main__":
    unittest.main()
