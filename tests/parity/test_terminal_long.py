"""Offline terminal stress: real PTY geometry, synchronized frames and mouse reports."""
import base64
import os
import re
import signal
import unittest

from test_tui import answer, fixture, mouse, run


def resize(t, width, height):
    start = len(t.read())
    t.size(width, height)
    t.child.send_signal(signal.SIGWINCH)
    t.wait(lambda: b"\x1b[?2026l" in t.read()[start:], f"frame at {width}x{height}")
    if width >= 40:
        t.wait(lambda: "mock-view-model" in t.rows()[-1], "resized editor")


def click(t, row, col=8):
    t.send(mouse(0, col, row) + mouse(0, col, row, True))


@unittest.skipUnless(os.name == "posix", "PTY fixtures require POSIX")
class LongTerminalTest(unittest.TestCase):
    def test_long_run_heading_scroll_collapse_and_resume(self):
        code = "for(let i=100;i<280;i++) console.log('detail-'+i+' '+ 'x'.repeat(46))"
        with fixture([run(code, "long"), answer("reading complete")]) as (t, _, requests):
            t.send("inspect long output\r")
            t.expect("reading complete")

            def exercise(term):
                term.expect("reading complete")
                term.send("\x0f")
                term.expect("detail-100")
                term.expect("Show full result")
                self.assertFalse(term.shown("detail-120"))
                click(term, next(i for i, row in enumerate(term.rows()) if "Show full result" in row))
                term.expect("detail-120")
                self.assertTrue(term.shown("detail-100"))
                term.send(mouse(65, 2, 10) * 8)
                term.expect("detail-142")
                self.assertEqual(term.rows()[0].strip(" ▐"), "Run")
                first = next(re.search(r"detail-\d+", r)[0] for r in term.rows() if "detail-" in r)
                for width, height in [(42, 18), (80, 27), (50, 21), (120, 32)] * 2:
                    resize(term, width, height)
                    self.assertEqual(term.rows()[0].strip(" ▐"), "Run")
                    self.assertIn(first, term.rows()[1])
                # The sticky control is not a selection endpoint: dragging to it
                # must not copy the entire off-screen prefix of the Run.
                start = len(term.read())
                term.send(mouse(0, 16, 1) + mouse(32, 7, 0) + mouse(0, 7, 0, True)
                          + mouse(2, 7, 0) + mouse(2, 7, 0, True))
                pattern = rb"\x1b\]52;c;([A-Za-z0-9+/=]*)\x1b\\"
                term.wait(lambda: re.search(pattern, term.read()[start:]), "sticky boundary copy")
                self.assertEqual(base64.b64decode(re.search(pattern, term.read()[start:])[1]), first.encode())
                term.send("\x1b[6~")
                term.expect("detail-165")
                self.assertEqual(term.rows()[0].strip(" ▐"), "Run")
                click(term, 0)
                term.expect("reading complete")
                self.assertFalse(term.shown("detail-"))
                self.assertEqual(sum(r.strip(" ▐") == "Run" for r in term.rows()), 1)
                term.send("\x0f")
                term.expect("detail-100")
                term.send("\x1b[1;5F")
                term.expect("detail-279")
                term.expect("Show preview")
                term.send("\x0f")
                term.wait(lambda: not term.shown("Show preview"), "keyboard collapse")
                term.expect("reading complete")

            exercise(t)
            with t.resume("-c") as resumed:
                exercise(resumed)
            self.assertEqual(len(requests), 2)

    def test_scrolled_reflow_user_card_and_copy(self):
        reply = "\n".join(f"- row-{i:04} 中文 " + "body " * 12 for i in range(600))
        with fixture([answer(reply)]) as (t, _, requests):
            t.send("mouse test\r")
            t.expect("row-0599")
            t.send("\x1b[1;5H")
            t.expect("mouse test")
            self.assertEqual([r.rstrip(" ▐") for r in t.rows()[:3]], [" ▎", " ▎ mouse test", " ▎"])
            start = len(t.read())
            t.send(mouse(0, 3, 1) + mouse(32, 12, 1) + mouse(0, 12, 1, True))
            t.wait(lambda: b"\x1b[?2026l" in t.read()[start:], "selection frame")
            self.assertNotIn(b"\x1b]52;", t.read()[start:])
            t.send(mouse(2, 12, 1) + mouse(2, 12, 1, True))
            pattern = rb"\x1b\]52;c;([A-Za-z0-9+/=]*)\x1b\\"
            t.wait(lambda: re.search(pattern, t.read()[start:]), "explicit copy")
            self.assertEqual([base64.b64decode(m) for m in re.findall(pattern, t.read()[start:])],
                             [b"mouse test"])
            t.send(mouse(64, 1, 2) + mouse(65, 1, 2) * 50)
            t.expect("row-0147")
            t.send("draft中文")
            t.expect("draft中文")
            for width, height in [(44, 16), (97, 29), (53, 19), (120, 32)] * 3:
                resize(t, width, height)
                self.assertIn("row-0147", t.rows()[0])
                self.assertIn("draft中文", t.rows()[-2])
            # Same-size SIGWINCH also covers a coalesced shrink/grow: a
            # terminal may have lost cells even if its final size is unchanged.
            before = len(t.read())
            resize(t, 120, 32)
            self.assertIn(b"row-0147", t.read()[before:])
            t.send("\x1b[1;5F")
            t.expect("row-0599")
            self.assertEqual(len(requests), 1)

    def test_resize_cancels_mouse_gesture_and_keeps_large_paste_atomic(self):
        with fixture([run("42", "one"), answer("ready"), answer("received")]) as (t, _, requests):
            t.send("start\r")
            t.expect("ready")
            row = next(i for i, r in enumerate(t.rows()) if r.strip() == "Run")
            t.send(mouse(0, 5, row))
            resize(t, 7, 3)
            resize(t, 120, 32)
            t.send(mouse(0, 5, row, True))
            payload = "first\r\n" + "/help\r\n  indented\t中文\r" * 1000 + "last"
            t.send("\x1b[200~" + payload + "\x1b[201~")
            t.expect("[Pasted #1")
            self.assertFalse(t.shown("Script"))
            for width, height in [(42, 12), (7, 3), (103, 28), (120, 32)] * 2:
                resize(t, width, height)
            t.send("\x1b[Dbefore-\x1b[C-after")
            t.expect("before-[Pasted #1")
            t.expect("-after")
            self.assertEqual(len(requests), 2)
            t.send("\r")
            t.expect("received")
            self.assertEqual(len(requests), 3)
            normalized = payload.replace("\r\n", "\n").replace("\r", "\n")
            self.assertEqual(requests[-1]["messages"][-1]["content"], "before-" + normalized + "-after")


if __name__ == "__main__":
    unittest.main()
