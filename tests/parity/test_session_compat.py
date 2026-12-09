"""Pinned Zig text history, compaction and repair fixtures, without host tools."""
import json
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import test_loop
from test_loop import answer, chat_wire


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

    def test_explicit_offline_fork_preserves_parent(self):
        inherited = [message('user', 'old prompt'), message('assistant', 'old reply')]
        path, header = self.fixture({'from': 1, 'messages': inherited})
        before = path.read_bytes()
        result = self.invoke('session', 'fork', path.stem)
        self.assertEqual(result.returncode, 0, result.stderr)
        child = path.parent / (result.stdout.strip() + '.jsonl')
        self.assertNotEqual(child, path)
        fork = self.rows(child)[0]
        self.assertEqual(fork['parent_session_id'], path.stem)
        self.assertEqual(fork['cache_key'], path.stem)
        self.assertEqual(fork['messages'], header['messages'] + inherited)
        self.assertEqual(path.read_bytes(), before)
        self.assertEqual(self.requests, [])
        self.replies.append(answer('child answer'))
        self.ask(child, 'child prompt')
        self.assertEqual(self.requests[-1][2]['messages'], header['messages'] + inherited + [message('user', 'child prompt')])
        self.assertEqual(path.read_bytes(), before)

    def test_project_session_picker_prefix_and_latest_exclude_empty_and_children(self):
        path, header = self.fixture({"from": 1, "messages": [
            message("user", "first project prompt"), message("assistant", "first reply")]})
        # Another committed project Session sharing the same prefix.
        other = path.with_name("ab" + "b" * 30 + ".jsonl")
        other.write_bytes(row(header) + row({"from": 1, "messages": [
            message("user", "second project prompt"), message("assistant", "second reply")]}))
        empty = path.with_name("c" * 32 + ".jsonl")
        empty.write_bytes(row(header))
        child = path.with_name("d" * 32 + ".jsonl")
        child.write_bytes(row(dict(header, parent_session_id=path.stem)) + row({"from": 1, "messages": [
            message("user", "child prompt"), message("assistant", "child reply")]}))
        foreign = path.with_name("e" * 32 + ".jsonl")
        foreign.write_bytes(row(dict(header, cwd=str(self.tmp / "other"))) + row({"from": 1, "messages": [
            message("user", "foreign prompt"), message("assistant", "foreign reply")]}))
        # Stable newest-first ordering independent of filesystem timestamp precision.
        import os
        os.utime(path, (100, 100))
        os.utime(other, (200, 200))
        original = {p: p.read_bytes() for p in [path, other, empty, child, foreign]}
        self.replies.extend([answer("latest reply"), answer("resumed reply")])
        result = self.invoke("-c", text="/resume\n/resume a\n/resume f\n/resume ../outside\n"
                             "latest prompt\n/resume aa\nresumed prompt\n/quit\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Several Sessions start with that ID", result.stderr)
        self.assertIn("No Session here starts with that ID", result.stderr)
        self.assertIn("Invalid Session ID", result.stderr)
        self.assertIn(other.stem + " · second project prompt", result.stderr)
        self.assertIn(path.stem + " · first project prompt", result.stderr)
        for ignored in (empty, child, foreign):
            self.assertNotIn(ignored.stem, result.stderr)
            self.assertEqual(ignored.read_bytes(), original[ignored])
        self.assertEqual(len(self.requests), 2)
        self.assertEqual(self.requests[0][2]["messages"], header["messages"] + [
            message("user", "second project prompt"), message("assistant", "second reply"),
            message("user", "latest prompt")])
        self.assertEqual(self.requests[1][2]["messages"], header["messages"] + [
            message("user", "first project prompt"), message("assistant", "first reply"),
            message("user", "resumed prompt")])
        self.assertTrue(path.read_bytes().startswith(original[path]))
        self.assertTrue(other.read_bytes().startswith(original[other]))

    def test_offline_fork_rejects_torn_parent_without_repair(self):
        path, _ = self.fixture()
        with path.open('ab') as stream:
            stream.write(b'{torn')
        before = path.read_bytes()
        result = self.invoke('session', 'fork', path.stem)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('needs recovery before branching', result.stderr)
        self.assertEqual(path.read_bytes(), before)
        self.assertEqual(list(path.parent.glob('*.jsonl')), [path])
        self.assertEqual(self.requests, [])

    def test_oversized_record_rejected_without_repair(self):
        import hashlib
        path, _ = self.fixture()
        with path.open('ab') as stream:
            for _ in range(65):
                stream.write(b'x' * (1024 * 1024))
        def digest():
            with path.open('rb') as stream:
                return hashlib.file_digest(stream, 'sha256').hexdigest()
        before = digest()
        result = self.ask(path, 'never requested', ok=False)
        self.assertIn('Session record exceeds size limit', result.stdout + result.stderr)
        self.assertEqual(digest(), before)
        self.assertEqual(self.requests, [])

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
            {"from": 5, "messages": recent, "context_tokens": 2100,"effort":"low"})
        before = path.read_bytes()
        self.replies.extend([answer("handoff"), 400])
        self.ask(path, "uncommitted prompt", ok=False)
        summary_request, failed_request = [r[2] for r in self.requests]
        self.assertNotIn("tools", summary_request)
        self.assertNotIn("uncommitted prompt", json.dumps(summary_request))
        compacted = [message("user", "Earlier session summary:\nhandoff")] + recent
        expected = header["messages"] + compacted
        self.assertEqual(failed_request["messages"],
                         chat_wire(expected) + [message("user", "uncommitted prompt")])
        self.assertTrue(path.read_bytes().startswith(before))
        compact, diagnostic = self.rows(path)[-2:]
        self.assertEqual(compact["from"], 1)
        # A legacy null optional field is accepted on replay and the new
        # canonical Zig-compatible replacement omits it.
        canonical=[dict(m) for m in compacted]
        canonical[2].pop("content")
        canonical[2]["step_effort"]={"effort":"low"}
        self.assertEqual(compact["messages"],canonical)
        self.assertLessEqual(compact["context_tokens"], 1000)
        self.assertNotIn("usage", compact)
        self.assertNotIn("model_ms", compact)
        self.assertEqual(diagnostic["diagnostic"]["step"], 4)
        self.replies.append(answer("recovered"))
        self.ask(path, "new prompt")
        self.assertEqual(len(self.requests), 3)
        self.assertEqual(self.requests[-1][2]["messages"],
                         chat_wire(expected) + [message("user", "new prompt")])
        self.assertEqual(self.rows(path)[-1]["from"], len(expected))

    def fork_fixture(self):
        # Pinned session.zig/log schema: inherited messages (including
        # synthetic closing results) live in the child header, not Steps.
        root, root_header = self.fixture(
            {"from": 1, "messages": [message("user", "root"), message("assistant", "parent answer")]})
        child = root.with_name("b" * 32 + ".jsonl")
        inherited = root_header["messages"] + [
            message("user", "old"), message("assistant", "x" * 3000),
            message("user", "older"), message("assistant", "y" * 3000),
            message("user", "delegate"),
            message("assistant", None, tool_calls=[
                {"id": "c", "type": "function", "function": {"name": "run", "arguments": "{}"}}]),
            message("tool", f"[forked as child agent a1 from session {root.stem}; this tool call continues independently in the parent session; its result is not available in this child]", tool_call_id="c"),
        ]
        header = dict(root_header, messages=inherited, parent_session_id=root.stem,
                      forked_from={"session": root.stem, "message_count": len(inherited) - 1},
                      cache_key=root.stem, context_tokens=2200,
                      plugin_skills=[], mcp_servers=[])
        child.write_bytes(row(header))
        return root, child, header

    def test_fork_resume_first_request_ordinal_and_root_latest(self):
        self.env["NIB_CONTEXT_WINDOW"] = "2000"
        root, child, header = self.fork_fixture()
        original = root.read_bytes()
        self.replies.append(400)
        self.ask(child, "failed child", ok=False)
        self.assertEqual(self.rows(child)[-1]["diagnostic"]["step"], 1)
        self.assertEqual(self.requests[-1][2]["messages"],
                         chat_wire(header["messages"]) + [message("user", "failed child")])
        self.replies.append(answer("child answer"))
        self.ask(child, "child first")
        self.assertEqual(len(self.requests), 2)
        self.assertEqual(self.requests[-1][2]["messages"],
                         chat_wire(header["messages"]) + [message("user", "child first")])
        self.assertEqual(self.rows(child)[0], header)
        self.assertEqual(self.rows(child)[-1]["from"], len(header["messages"]))
        self.replies.extend([answer("handoff"), 400])
        self.ask(child, "child next", ok=False)
        self.assertNotIn("tools", self.requests[-2][2])
        compact, diagnostic = self.rows(child)[-2:]
        self.assertEqual(compact["from"], 1)
        self.assertEqual(diagnostic["diagnostic"]["step"], 2)
        self.assertEqual(root.read_bytes(), original)
        self.replies.append(answer("root resumed"))
        result = self.invoke("ask", "-c", "root next")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.requests[-1][2]["messages"],
                         header["messages"][:1] + [message("user", "root"),
                         message("assistant", "parent answer"), message("user", "root next")])

    def test_manual_focus_compaction_and_failed_summary_are_durable(self):
        path, header = self.fixture(
            {"from": 1, "messages": [message("user", "first"), message("assistant", "x" * 6000)]},
            {"from": 3, "messages": [message("user", "second"), message("assistant", "y" * 6000)]},
            {"from": 5, "messages": [message("user", "last"), message("assistant", "short result")]})
        before = path.read_bytes()
        self.replies.extend([400, answer(""), answer("focused summary")])
        result = self.invoke("--resume", path.stem,
                             text="/compact failed\n/compact empty\n/compact   test state  \n/quit\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("400", result.stderr)
        self.assertIn("compacted context:", result.stderr)
        self.assertEqual(len(self.requests), 3)
        for _, _, request in self.requests:
            self.assertNotIn("tools", request)
            self.assertEqual(request["messages"][0], header["messages"][0])
        self.assertTrue(self.requests[-1][2]["messages"][-1]["content"].endswith(
            "Additional focus from the user: test state"))
        self.assertTrue(path.read_bytes().startswith(before))
        self.assertEqual(len(self.rows(path)), 5)
        compact = self.rows(path)[-1]
        self.assertEqual(compact["from"], 1)
        self.assertEqual(compact["messages"][0]["content"], "Earlier session summary:\nfocused summary")
        self.assertIn(message("user", "last"), compact["messages"])
        self.replies.append(answer("resumed"))
        self.ask(path, "next")
        self.assertEqual(self.requests[-1][2]["messages"],
                         header["messages"] + compact["messages"] + [message("user", "next")])

    def test_manual_compaction_skips_short_history(self):
        path, _ = self.fixture()
        before = path.read_bytes()
        result = self.invoke("--resume", path.stem, text="/compact\n/quit\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("fewer than three complete Steps", result.stderr)
        self.assertEqual(path.read_bytes(), before)
        self.assertEqual(self.requests, [])

    def test_new_after_fork_is_independent_root(self):
        root, child, header = self.fork_fixture()
        before = child.read_bytes()
        self.replies.append(answer("fresh"))
        result = self.invoke("--resume", child.stem, text="/new\nfresh prompt\n/quit\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(child.read_bytes(), before)
        new, = set(child.parent.glob("*.jsonl")) - {root, child}
        fresh = self.rows(new)[0]
        for key in ("parent_session_id", "forked_from", "cache_key"):
            self.assertNotIn(key, fresh)
        self.assertNotEqual(fresh["messages"], header["messages"])
        self.assertEqual(len(self.requests[-1][2]["messages"]), 2)


if __name__ == "__main__":
    unittest.main()
