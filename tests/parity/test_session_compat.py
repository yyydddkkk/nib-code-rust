"""Pinned Zig text history, compaction and repair fixtures, without host tools."""
import json
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import test_loop
from test_loop import answer


def message(role, content, **fields):
    return dict(role=role, content=content, **fields)


def row(value):
    return (json.dumps(value, ensure_ascii=False) + "\n").encode()


class SessionCompatTest(unittest.TestCase):
    setUp = test_loop.LoopTest.setUp
    tearDown = test_loop.LoopTest.tearDown
    invoke = test_loop.LoopTest.invoke

    def fixture(self, *records):
        self.env["CODEX_HOME"] = str(self.tmp / "codex")
        directory = Path(self.env["NIB_HOME"]) / "sessions"
        directory.mkdir(parents=True, exist_ok=True)
        path = directory / ("a" * 32 + ".jsonl")
        header = dict(from_=0, provider="chat_completions", model="mock",
                      cwd=str(self.cwd), context_tokens=11,
                      messages=[message("system", "Frozen system 🙂")])
        header["from"] = header.pop("from_")
        path.write_bytes(row(header) + b"".join(row(r) for r in records))
        return path, header

    def ask(self, path, prompt, ok=True):
        result = self.invoke("ask", "--json", "--resume", path.stem, prompt)
        self.assertEqual(result.returncode == 0, ok, result.stdout + result.stderr)
        return result

    def rows(self, path):
        result = []
        for line in path.read_bytes().splitlines():
            try:
                result.append(json.loads(line))
            except ValueError:
                pass
        return result

    def test_compact_record_replays_retained_text_and_step_ordinal(self):
        # Mirrors log/replay.zig's retained-prefix test. The two appended
        # assistants count as Steps even though one is later superseded.
        kept = [message("user", "keep\n你好"), message("assistant", "answer 🙂")]
        summary = message("user", "Earlier session summary:\ncheckpoint")
        path, header = self.fixture(
            {"from": 1, "messages": kept, "context_tokens": 24},
            {"from": 3, "messages": [message("assistant", "x" * 131072)]},
            {"from": 3, "messages": [summary], "context_tokens": 20},
            # A model switch is an empty append, not a new Step.
            {"from": 4, "model": "other", "context_tokens": 20},
            {"diagnostic": {"step": 3, "error_name": "synthetic"},
             "messages": [], "context_tokens": 999999},
        )
        before = path.read_bytes()
        self.replies.append(400)
        self.ask(path, "failed", ok=False)
        expected = header["messages"] + kept + [summary]
        self.assertEqual(self.requests[-1][2]["model"], "other")
        self.assertEqual(self.requests[-1][2]["messages"],
                         expected + [message("user", "failed")])
        self.assertEqual(self.rows(path)[-1]["diagnostic"]["step"], 3)
        self.assertTrue(path.read_bytes().startswith(before))

        self.replies.append(answer("new answer"))
        self.ask(path, "next")
        self.assertEqual(self.requests[-1][2]["messages"],
                         expected + [message("user", "next")])
        step = self.rows(path)[-1]
        self.assertEqual(step["from"], 4)
        self.assertEqual(step["turn_step"], 1)
        self.assertEqual(step["messages"],
                         [message("user", "next"), message("assistant", "new answer")])
        self.replies.append(400)
        self.ask(path, "another failure", ok=False)
        self.assertEqual(self.rows(path)[-1]["diagnostic"]["step"], 4)
        self.assertEqual(self.rows(path)[0], header)

    def test_compact_suffix_repair_is_idempotent(self):
        prior = [message("user", "old"), message("assistant", "old answer")]
        compacted = [message("user", "Earlier session summary:\nkeep")]
        path, header = self.fixture(
            {"from": 1, "messages": prior}, {"from": 1, "messages": compacted})
        # Committed blank lines are benign. A complete JSON object without
        # its newline is not committed, even if it is a compaction.
        torn = row({"from": 1, "messages": [message("user", "discard")]})[:-1]
        with path.open("ab") as fp:
            fp.write(b"\n" + torn)
        before = path.read_bytes()
        self.replies.append(answer("one"))
        self.ask(path, "resume")
        expected = header["messages"] + compacted + [message("user", "resume")]
        self.assertEqual(self.requests[-1][2]["messages"], expected)
        self.assertTrue(path.read_bytes().startswith(before + b"!\n"))
        repair = [r for r in self.rows(path) if r.get("repair")]
        self.assertEqual(len(repair), 1)
        self.assertEqual(repair[0]["messages"], [])
        self.replies.append(answer("two"))
        self.ask(path, "again")
        self.assertEqual(self.requests[-1][2]["messages"],
                         expected + [message("assistant", "one"), message("user", "again")])
        self.assertEqual(sum(r.get("repair", False) for r in self.rows(path)), 1)

    def test_unrepaired_interior_corruption_rejected_without_mutation(self):
        path, _ = self.fixture()
        valid = row({"from": 1, "messages": [message("user", "later")]})
        with path.open("ab") as fp:
            fp.write(b"broken\n" + valid)
        before = path.read_bytes()
        result = self.ask(path, "never requested", ok=False)
        self.assertIn("unrepaired interior corruption", result.stdout + result.stderr)
        self.assertEqual(path.read_bytes(), before)
        self.assertEqual(self.requests, [])

    def test_invalid_compaction_cannot_discard_committed_history(self):
        for replacement in [
            {"from": 9, "messages": []},
            {"from": 1, "messages": [message("tool", "orphan", tool_call_id="c")]},
            {"from": 1, "messages": [message("assistant", None, tool_calls=[
                {"id": "c", "function": {"name": "run", "arguments": "{}"}}])]},
            {"from": 2, "messages": [message("system", "second system")]},
        ]:
            with self.subTest(replacement=replacement):
                path, _ = self.fixture(
                    {"from": 1, "messages": [message("user", "old"), message("assistant", "done")]},
                    replacement)
                before = path.read_bytes()
                self.ask(path, "never requested", ok=False)
                self.assertEqual(path.read_bytes(), before)
                self.assertEqual(self.requests, [])

    def test_blank_lines_and_explicit_repair_do_not_change_history(self):
        path, header = self.fixture()
        committed = [message("user", "kept"), message("assistant", "answer")]
        with path.open("ab") as fp:
            fp.write(b"\n" + row({"from": 1, "messages": committed}) +
                     b"{\n" + row({"repair": True}) + b"\n")
        before = path.read_bytes()
        self.replies.append(answer("done"))
        self.ask(path, "next")
        self.assertEqual(self.requests[-1][2]["messages"],
                         header["messages"] + committed + [message("user", "next")])
        self.assertTrue(path.read_bytes().startswith(before))
        self.assertEqual(sum(r.get("repair", False) for r in self.rows(path)), 1)
        self.assertEqual(self.rows(path)[-1]["from"], 3)

    def test_auto_compaction_retains_recent_user_and_tool_group_after_failed_step(self):
        self.env["NIB_CONTEXT_WINDOW"] = "2000"
        recent = [message("user", "exact recent question"),
                  message("assistant", None, tool_calls=[
                      {"id": "c", "type": "function",
                       "function": {"name": "run", "arguments": '{"code":"1"}'}}]),
                  message("tool", "recorded value", tool_call_id="c")]
        path, header = self.fixture(
            {"from": 1, "messages": [message("user", "older"), message("assistant", "x" * 3000)]},
            {"from": 3, "messages": [message("user", "old"), message("assistant", "y" * 3000)]},
            {"from": 5, "messages": recent, "context_tokens": 2100})
        before = path.read_bytes()
        self.replies.extend([answer("handoff"), 400])
        self.ask(path, "uncommitted prompt", ok=False)
        summary_request, failed_request = [r[2] for r in self.requests]
        self.assertNotIn("tools", summary_request)
        self.assertNotIn("uncommitted prompt", json.dumps(summary_request))
        compacted = [message("user", "Earlier session summary:\nhandoff")] + recent
        expected = header["messages"] + compacted
        self.assertEqual(failed_request["messages"],
                         expected + [message("user", "uncommitted prompt")])
        self.assertTrue(path.read_bytes().startswith(before))
        compact, diagnostic = self.rows(path)[-2:]
        self.assertEqual(compact["from"], 1)
        self.assertEqual(compact["messages"], compacted)
        self.assertLessEqual(compact["context_tokens"], 1000)
        self.assertNotIn("usage", compact)
        self.assertNotIn("model_ms", compact)
        self.assertEqual(diagnostic["diagnostic"]["step"], 4)
        self.replies.append(answer("recovered"))
        self.ask(path, "new prompt")
        self.assertEqual(len(self.requests), 3)
        self.assertEqual(self.requests[-1][2]["messages"],
                         expected + [message("user", "new prompt")])
        self.assertEqual(self.rows(path)[-1]["from"], len(expected))


if __name__ == "__main__":
    unittest.main()
