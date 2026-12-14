"""Automatic handoff of read-only Runs through actual offline Sessions."""
import json
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import test_loop


def runs(*scripts):
    reply = test_loop.run_call(scripts[0])
    calls = reply["choices"][0]["message"]["tool_calls"]
    for index, code in enumerate(scripts[1:], 2):
        call = test_loop.run_call(code)["choices"][0]["message"]["tool_calls"][0]
        calls.append(dict(call, id=f"run-{index}"))
    return reply


def follow(code):
    reply = runs(code)
    reply["choices"][0]["message"]["tool_calls"][0]["id"] = "follow"
    return reply


class AutoRuns(unittest.TestCase):
    tearDown = test_loop.LoopTest.tearDown
    invoke = test_loop.LoopTest.invoke

    def setUp(self):
        test_loop.LoopTest.setUp(self)
        self.env.update(NIB_PROVIDER="chat_completions", NIB_BACKGROUND_RUNS="on",
                        NIB_RECORD="on", CODEX_HOME=str(self.tmp / "codex"))
        self.home = Path(self.env["NIB_HOME"])
        self.home.mkdir()
        (self.home / "config.toml").write_text("[limits]\nrun_background_after_ms=30\n")

    def ask(self, *replies):
        self.replies.extend([*replies, test_loop.answer("done")])
        result = self.invoke("ask", "--json", "run fixture")
        self.assertEqual(result.returncode, 0, result.stdout[-2000:] + result.stderr)
        self.assertEqual(result.stderr, "")
        events = list(map(json.loads, result.stdout.splitlines()))
        self.sid = events[0]["start"]["session_id"]
        self.log = self.home / "sessions" / (self.sid + ".jsonl")
        self.rows = list(map(json.loads, self.log.read_text().splitlines()))
        self.ends = [e["run_end"] for e in events if "run_end" in e]
        self.tasks = [r["background"] for r in self.rows if "background" in r]

    def test_read_only_handoff_overlaps_and_replays(self):
        (self.cwd / "input.txt").write_text("preserved")
        code = 'console.log("before"); await tools.sleep(650); (await tools.read({path:"input.txt"})).text'
        self.ask(runs(code, 'await tools.sleep(10); 42'), follow('await tools.wait(["r1"])'))
        self.assertEqual(self.ends[0]["background_id"], "r1")
        self.assertIn("continuing in background as r1", self.ends[0]["output"])
        self.assertEqual(self.ends[1]["output"], "result: 42")
        self.assertNotIn("background_id", self.ends[2])
        self.assertEqual([e["state"] for e in self.tasks], ["started", "finished"])
        completion = self.tasks[-1]["completion"]
        self.assertEqual((completion["step"], completion["run_index"]), (1, 0))
        self.assertEqual(completion["output"], 'before\nresult: "preserved"')
        result = json.loads(self.ends[-1]["output"].removeprefix("result: "))
        self.assertEqual(result["results"][0]["output"], completion["output"])
        deliveries = [d for r in self.rows for d in r.get("deliveries", [])]
        self.assertEqual([d["via"] for d in deliveries], ["wait"])
        rows = list(map(json.loads, self.log.with_suffix(".calls.jsonl").read_text().splitlines()))
        groups = [(r["step"], r["run"]) for r in rows if "meta" in r]
        self.assertEqual(sorted(groups), [(1, 0), (1, 1), (2, 0)])
        self.assertEqual(groups[0], (1, 1))
        (self.cwd / "input.txt").unlink()
        replay = self.invoke("replay", self.sid, "--all", "--json")
        self.assertEqual(replay.returncode, 0, replay.stderr)
        report = json.loads(replay.stdout)
        self.assertEqual((report["matched"], report["total"]), (3, 3), report)
        self.assertEqual(len(self.requests), 3)

    def test_late_failure_arrives_once_before_final_answer(self):
        self.ask(runs('await tools.sleep(350); throw Error("late fixture")'),
                 test_loop.answer("provisional"))
        self.assertFalse(self.tasks[-1]["ok"])
        self.assertIn("late fixture", self.tasks[-1]["completion"]["output"])
        messages = self.requests[-1][2]["messages"]
        self.assertNotIn("provisional", json.dumps(messages))
        self.assertEqual(sum("late fixture" in m.get("content", "") for m in messages), 1)

    def test_stop_joins_and_does_not_report_success(self):
        self.ask(runs("await tools.sleep(60000); 99"),
                 follow('const s=await tools.stop({id:"r1",reason:"test"});'
                        'const w=await tools.wait(["r1"]); [s.stopped,w.results[0].ok]'))
        self.assertEqual(self.ends[-1]["output"], "result: [true,false]")
        self.assertEqual([t["state"] for t in self.tasks], ["started", "finished"])
        self.assertFalse(self.tasks[-1]["ok"])
        self.assertFalse(self.tasks[-1]["completion"]["ok"])

    def test_no_effects_after_handoff(self):
        self.ask(runs('await tools.sleep(400); await tools.write({path:"blocked",content:"bad"})'),
                 follow('await tools.wait(["r1"])'))
        self.assertFalse((self.cwd / "blocked").exists())
        self.assertFalse(self.tasks[-1]["ok"])
        self.assertIn("background Run allows only", self.tasks[-1]["result"])

    def test_effectful_run_stays_foreground(self):
        self.ask(runs('await tools.write({path:"out",content:"ok"}); await tools.sleep(200); 42'))
        self.assertEqual(self.tasks, [])
        self.assertEqual(self.ends[0]["output"], "result: 42")
        self.assertEqual((self.cwd / "out").read_text(), "ok")

    def test_eight_active_runs_leave_ninth_in_foreground(self):
        jobs = ["await tools.sleep(60000); 1"] * 8
        cancel = """const ids = Array.from({length:8}, (_, i) => 'r'+(i+1));
                    for (const id of ids) await tools.stop({id, reason:"fixture cleanup"});
                    (await tools.wait(ids)).results.map(x=>x.ok)"""
        self.ask(runs(*jobs, "await tools.sleep(180); 9"), follow(cancel))
        self.assertEqual([e.get("background_id") for e in self.ends],
                         [f"r{i}" for i in range(1, 9)] + [None, None])
        self.assertEqual(self.ends[8]["output"], "result: 9")
        self.assertEqual(json.loads(self.ends[-1]["output"].removeprefix("result: ")), [False] * 8)
        self.assertEqual(len(self.tasks), 16)

    def test_failed_parent_joins_background_and_reopens_cleanly(self):
        self.replies.extend([runs("await tools.sleep(60000); 1"), 400])
        failed = self.invoke("ask", "--json", "start")
        self.assertNotEqual(failed.returncode, 0)
        events = list(map(json.loads, failed.stdout.splitlines()))
        sid = events[0]["start"]["session_id"]
        path = self.home / "sessions" / (sid + ".jsonl")
        rows = list(map(json.loads, path.read_text().splitlines()))
        tasks = [r["background"] for r in rows if "background" in r]
        self.assertEqual([t["state"] for t in tasks], ["started", "finished"])
        self.assertFalse(tasks[-1]["ok"])
        self.replies.append(test_loop.answer("recovered"))
        resumed = self.invoke("ask", "--json", "--resume", sid, "recover")
        self.assertEqual(resumed.returncode, 0, resumed.stderr)
        self.assertEqual(len(self.requests), 3)
        history = self.requests[-1][2]["messages"]
        self.assertEqual(sum("background run r1 finished" in m.get("content", "") for m in history), 1)

    def test_default_is_foreground(self):
        del self.env["NIB_BACKGROUND_RUNS"]
        self.ask(runs("await tools.sleep(200); 42"))
        self.assertEqual(self.tasks, [])
        self.assertEqual(self.ends[0]["output"], "result: 42")


if __name__ == "__main__":
    unittest.main()
