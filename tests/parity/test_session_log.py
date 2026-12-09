"""Offline Session record, recovery and stats-reader compatibility."""
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import test_loop
from test_loop import answer, chat_wire, run_call

ROOT = Path(__file__).resolve().parents[2]


class SessionLogTest(unittest.TestCase):
    setUp = test_loop.LoopTest.setUp
    tearDown = test_loop.LoopTest.tearDown
    invoke = test_loop.LoopTest.invoke

    def ask(self, *args, ok=True):
        result = self.invoke("ask", "--json", *args)
        self.assertEqual(result.returncode == 0, ok, result.stdout + result.stderr)
        events = [json.loads(line) for line in result.stdout.splitlines()]
        self.assertEqual(result.stderr, "")
        self.assertIn("end" if ok else "error", events[-1])
        return events

    def path(self, events):
        return Path(self.env["NIB_HOME"]) / "sessions" / (events[0]["start"]["session_id"] + ".jsonl")

    def records(self, path):
        result = []
        for line in path.read_text().splitlines():
            try:
                result.append(json.loads(line))
            except ValueError:
                pass
        return result

    def test_completed_step_survives_failure_and_resume(self):
        first = run_call("6 * 7")
        first["usage"] = {"prompt_tokens": 100, "completion_tokens": 5}
        self.replies.extend([first, 400])
        events = self.ask("calculate", ok=False)
        path = self.path(events)
        header, step, diagnostic = self.records(path)
        self.assertEqual(step["turn_step"], 1)
        self.assertEqual(step["from"], 1)
        self.assertEqual(diagnostic["diagnostic"]["step"], 2)
        self.assertEqual(diagnostic["messages"], [])
        self.assertNotIn("usage", diagnostic)
        self.assertEqual(events[-1]["error"]["steps"], 1)
        self.assertEqual(step["run_results"][0]["tool_call_id"], "run-1")
        self.assertEqual(step["output_bytes"], len(step["messages"][-1]["content"].encode()))
        # The runtime presents a bounded human-readable preview, while the\n        # model history and durable record retain the exact structured result.\n        recorded = json.loads(step["messages"][-1]["content"])\n        self.assertTrue(recorded["ok"])\n        self.assertEqual(recorded["value"], "42")\n        self.assertEqual(next(e["run_end"]["output"] for e in events if "run_end" in e), "result: 42")
        self.assertEqual(events[-1]["error"]["timing"]["output_bytes"], step["output_bytes"])
        self.assertEqual(events[-1]["error"]["usage"]["prompt_tokens"], 100)
        safe = path.read_bytes()
        self.replies.append(400)
        self.ask("--resume", path.stem, "failed first Step", ok=False)
        self.assertTrue(path.read_bytes().startswith(safe))
        self.replies.append(answer("recovered"))
        done = self.ask("-c", "recover")
        self.assertEqual(self.path(done), path)
        self.assertEqual(self.requests[-1][2]["messages"],
                         chat_wire(header["messages"] + step["messages"]) + [{"role":"user","content":"recover"}])
        self.assertIsNone(step["messages"][1]["content"])
        self.assertEqual(self.records(path)[-1]["turn_step"], 1)
        self.assertEqual(self.records(path)[0], header)
        self.assertEqual(path.stat().st_mode & 0o777, 0o600)

    def test_repair_does_not_commit_unterminated_json(self):
        self.replies.append(answer("first"))
        path = self.path(self.ask("one"))
        history = self.requests[-1][2]["messages"] + [{"role":"assistant","content":"first"}]
        # Even a syntactically valid object lacks a commit newline.
        with path.open("a") as fp:
            fp.write('{"from":\n')
            fp.write(json.dumps({"from":len(history), "messages":[{"role":"user","content":"uncommitted"}]}))
        self.replies.append(answer("second"))
        self.ask("--resume", path.stem, "two")
        self.assertEqual(self.requests[-1][2]["messages"], history + [{"role":"user","content":"two"}])
        self.assertTrue(any(r.get("repair") for r in self.records(path)))
        count = len(self.records(path))
        self.replies.append(answer("third"))
        self.ask("--resume", path.stem, "three")
        self.assertEqual(len(self.records(path)), count + 1)

    @unittest.skipUnless(os.name == "posix", "POSIX file locking")
    def test_locked_session_and_invalid_id(self):
        import fcntl
        self.replies.append(answer("first"))
        path = self.path(self.ask("one"))
        with path.open() as fp:
            fcntl.flock(fp, fcntl.LOCK_EX | fcntl.LOCK_NB)
            self.ask("--resume", path.stem, "locked", ok=False)
        self.ask("--resume", "../outside", "invalid", ok=False)
        self.assertEqual(len(self.requests), 1)

    def test_legacy_record_reasoning_and_latest_root(self):
        directory = Path(self.env["NIB_HOME"]) / "sessions"
        directory.mkdir(parents=True)
        path = directory / ("a" * 32 + ".jsonl")
        rows = [
            {"from":0,"provider":"chat_completions","model":"legacy","cwd":str(self.cwd),
             "messages":[{"role":"system","content":"old system"}]},
            {"from":1,"messages":[{"role":"user","content":"old user"},
                {"role":"assistant","content":None,"reasoning_content":"old reasoning","tool_calls":[
                    {"id":"old-call","function":{"name":"run","arguments":'{"code":"1"}'}}]},
                {"role":"tool","tool_call_id":"old-call","content":"old result","run_ok":True}]},
        ]
        path.write_text("".join(json.dumps(r)+"\n" for r in rows))
        child = directory / ("b" * 32 + ".jsonl")
        child.write_text(json.dumps(dict(rows[0], parent_session_id=path.stem))+"\n")
        self.replies.append(answer("new"))
        events = self.ask("--continue", "new user")
        self.assertEqual(self.path(events), path)
        request = self.requests[-1][2]
        self.assertEqual(request["model"], "legacy")
        self.assertEqual(request["messages"][0]["content"], "old system")
        self.assertEqual(request["messages"][2]["reasoning_content"], "old reasoning")
        self.assertNotIn("content", request["messages"][2])
        self.assertEqual(request["messages"][2]["tool_calls"][0]["type"], "function")
        self.assertNotIn("run_ok", request["messages"][3])
        self.assertEqual(self.records(path)[0], rows[0])

    def test_chat_reasoning_provenance_survives_resume_and_model_change(self):
        reply = answer("first")
        reply["choices"][0]["message"]["reasoning_content"] = "synthetic-chat-reason"
        self.replies.append(reply)
        path = self.path(self.ask("one"))
        recorded = self.records(path)[1]["messages"][-1]
        self.assertEqual(recorded["reasoning"]["data"], "synthetic-chat-reason")
        self.assertEqual(recorded["continuation"]["provider"], "chat_completions")
        self.assertEqual(recorded["continuation"]["model"], "mock")
        self.replies.append(answer("second"))
        self.ask("--resume", path.stem, "two")
        self.assertEqual(self.requests[-1][2]["messages"][2]["reasoning_content"], "synthetic-chat-reason")

        # A reference-style later Step changes the active model. The old
        # Keep the original provenance; Zig replays Chat reasoning across
        # models within the same service.
        history_len = len(self.requests[-1][2]["messages"]) + 1
        with path.open("a") as fp:
            fp.write(json.dumps({"from":history_len, "model":"other",
                "messages":[{"role":"assistant","content":"changed"}]})+"\n")
        self.replies.append(answer("third"))
        events = self.ask("--resume", path.stem, "three")
        request = self.requests[-1][2]
        self.assertEqual(request["model"], "other")
        self.assertEqual(request["messages"][2], {"role":"assistant","content":"first",
                                                "reasoning_content":"synthetic-chat-reason"})
        self.assertEqual(self.records(path)[1]["messages"][-1], recorded)
        self.assertNotIn("synthetic-chat-reason", json.dumps(events))

    def test_stats_read_actual_records(self):
        reply = run_call("throw new Error('synthetic')")
        reply["usage"] = {"prompt_tokens":100,"completion_tokens":5}
        done = answer("done")
        done["usage"] = {"prompt_tokens":150,"completion_tokens":8}
        self.replies.extend([reply, done])
        path = self.path(self.ask("stats"))
        report = json.loads(subprocess.check_output(
            [sys.executable, str(ROOT / "scripts/stats.py"), str(path), "--json"], env=self.env))
        for k, v in dict(sessions=1, steps=2, runs=1, runs_failed=1, turns=1).items():
            self.assertEqual(report["overall"][k], v)
        self.assertEqual(report["usage"]["prompt_tokens"], 250)
        database = self.tmp / "stats.db"
        sys.path.insert(0, str(ROOT / "scripts"))
        import stats_db
        with stats_db.open_database(database) as connection:
            self.assertEqual(stats_db.import_session(connection, path), "imported")
            self.assertEqual(connection.execute("select count(*) from steps where status='complete'").fetchone(), (2,))
            self.assertEqual(connection.execute("select ok, tool_call_id from runs").fetchone(), (0, "run-1"))
            self.assertEqual(connection.execute("select sum(prompt_tokens) from steps").fetchone(), (250,))
        with sqlite3.connect(database) as connection:
            self.assertNotIn("synthetic", "\n".join(connection.iterdump()))


if __name__ == "__main__":
    unittest.main()
