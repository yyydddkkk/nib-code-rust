#!/usr/bin/env python3
"""Offline Run runtime gate. OS host and worker scheduler assertions are deferred."""
import json
import os
import signal
import time
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

BIN = Path(os.environ.get("NIB_TEST_BIN", Path(__file__).resolve().parents[2] / "target/debug/nib")).resolve()
BUDGET = 32 * 1024

# The reference benchmark's offline statistics/schema checks are independent
# of the deferred native trace producer.
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from test_bench_scheduler import BenchmarkStatistics, bench
import test_loop
import test_provider_protocols as protocols


class SandboxRun(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="nib-run-")
        self.addCleanup(tmp.cleanup)
        self.cwd = Path(tmp.name)
        self.env = {key: os.environ[key] for key in ("PATH", "SYSTEMROOT", "TMPDIR") if key in os.environ}
        self.env.update(HOME=tmp.name, USERPROFILE=tmp.name, NIB_HOME=tmp.name)

    def js(self, code, *, record=False, ok=True):
        args = [str(BIN), "js"]
        if record:
            args.append("--record")
        process = subprocess.run(args + [code], cwd=self.cwd, env=self.env,
                                 capture_output=True, text=True, timeout=10)
        self.assertEqual(process.returncode, 0 if ok else 1, process.stderr)
        return json.loads(process.stdout)

    def test_completion_and_top_level_await(self):
        self.assertEqual(self.js("const x=[1,2].map(v=>v*2); ({a:x})")["value"], '{"a":[2,4]}')
        result = self.js("console.log('hi', {n:1}); await Promise.resolve(7)")
        self.assertEqual(result["value"], "7")
        self.assertEqual(result["logs"], 'hi {"n":1}\n')
        self.assertNotIn("value", self.js("undefined"))
        self.assertEqual(self.js("Promise.resolve(5)")["value"], "5")

    def test_fresh_runtime_and_no_host_capabilities(self):
        self.js("globalThis.x = 42")
        self.assertEqual(self.js("typeof x")["value"], '"undefined"')
        names = self.js("[typeof require,typeof process,typeof std,typeof os,typeof fetch,typeof __host,typeof __benchReceived]")
        self.assertEqual(json.loads(names["value"]), ["undefined"] * 7)
        self.assertEqual(self.js("Object.keys(tools)")["value"], "[]")

    def test_sync_async_errors_and_settlement(self):
        for code, error in (
            ("throw new TypeError('boom')", "TypeError: boom"),
            ("await Promise.reject(new Error('later'))", "Error: later"),
            ("await new Promise(()=>{})", "Error: script is still awaiting"),
            ("(", "SyntaxError:"),
        ):
            with self.subTest(code=code):
                result = self.js(code, ok=False)
                self.assertFalse(result["ok"])
                self.assertTrue(result["error"].startswith(error), result)
        result = self.js("Promise.resolve().then(()=>console.warn('unawaited')); throw 'failed'",
                         ok=False)
        self.assertEqual(result["logs"], "unawaited\n")
        self.assertEqual(result["error"], "failed")
        result = self.js("console.info('a'); console.warn('b'); console.error('c');")
        self.assertEqual(result["logs"], "a\nb\nc\n")

    def test_full_record_and_preview(self):
        code = "console.log('head'+'蓝'.repeat(20000)+'tail'); console.info('label'); 'done'"
        record = self.js(code, record=True)
        self.assertEqual(record["source"], code)
        self.assertEqual(record["end"], "ok")
        self.assertEqual(record["console"]["full"], "head" + "蓝" * 20000 + "tail\nlabel\n")
        self.assertEqual(record["console"]["bytes"], len(record["console"]["full"].encode()))
        self.assertEqual(record["console"]["count"], 2)
        self.assertFalse(record["console"]["full_truncated"])
        self.assertEqual(record["value"], '"done"')
        self.assertEqual(record["calls"]["tool_bytes"], 0)
        preview = self.js(code)
        self.assertTrue(preview["truncated"])
        self.assertIn("[entry 1 of 3 (console)]", preview["logs"])
        self.assertIn("head", preview["logs"])
        self.assertIn("tail", preview["logs"])
        self.assertIn("label", preview["logs"])
        self.assertIn('"done"', preview["value"])
        self.assertLessEqual(len((preview["logs"] + "result: " + preview["value"]).encode()), BUDGET)
        # Byte count excludes display headings and includes the original newline.
        import re
        omitted, total = map(int, re.search(r"\[(\d+) of (\d+) bytes omitted", preview["logs"]).groups())
        self.assertEqual(total, 60009)
        first = preview["logs"].split("[entry 2 of 3", 1)[0]
        self.assertEqual(total - omitted, len(("head" + "蓝" * first.count("蓝") + "tail\n").encode()))

    def test_limits_and_recovery(self):
        self.assertIn("source exceeds", self.js(" " * (64 * 1024 + 1), ok=False)["error"])
        result = self.js("let a=[]; for(;;) a.push(new Array(100000).fill(1))", record=True, ok=False)
        self.assertEqual(result["end"], "error")
        # QuickJS can fail to allocate the OOM exception itself and return null.
        self.assertTrue(result["error"] == "null" or "memory" in result["error"].lower(), result)
        self.assertEqual(self.js("new Array(100000).fill(1).length")["value"], "100000")
        # The runtime timeout is covered with short Limits in Rust tests.
        # The CLI uses the production budget and must respond to cancellation.
        if os.name == "posix":
            process = subprocess.Popen([str(BIN), "js", "--record", "for(;;){}"],
                                       cwd=self.cwd, env=self.env, text=True,
                                       stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            try:
                time.sleep(0.15)
                process.send_signal(signal.SIGINT)
                out, err = process.communicate(timeout=5)
                self.assertEqual(process.returncode, 1, err)
                self.assertEqual(json.loads(out)["end"], "cancelled")
            finally:
                if process.poll() is None:
                    process.kill()
                    process.communicate()
        self.assertEqual(self.js("21*2")["value"], "42")

    def test_legacy_run_comment_and_model_preview(self):
        # Local-only mock exercises the textual Run output contract.
        runs = [
            {"code": "1"},
            {"code": "2", "effort": "low"},
            {"code": '// @run: {"effort":"low"}\nconsole.log("head"+"x".repeat(50000)+"tail"); await Promise.resolve(3)'},
            {"code": 'throw new Error("effort probe failed")'},
            {"code": "5"},
        ]
        requests = []

        class Mock(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                requests.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
                index = len(requests) - 1
                if index < len(runs):
                    reply = {"choices": [{"message": {"role": "assistant", "tool_calls": [
                        {"id": f"r{index}", "type": "function", "function": {
                            "name": "run", "arguments": json.dumps(runs[index])}}]},
                        "finish_reason": "tool_calls"}]}
                else:
                    reply = {"choices": [{"message": {"role": "assistant", "content": "done"},
                                          "finish_reason": "stop"}]}
                body = json.dumps(reply).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        server = ThreadingHTTPServer(("127.0.0.1", 0), Mock)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            env = dict(self.env, NIB_BASE_URL=f"http://127.0.0.1:{server.server_port}/v1",
                       NIB_MODEL="mock", NIB_API_KEY="synthetic", NO_PROXY="127.0.0.1")
            process = subprocess.run([str(BIN), "ask", "--json", "--effort", "low", "calculate"],
                                     cwd=self.cwd, env=env, capture_output=True, text=True, timeout=10)
            self.assertEqual(process.returncode, 0, process.stderr)
            self.assertEqual(len(requests), 6)
            events = [json.loads(line) for line in process.stdout.splitlines()]
            ends = [e["run_end"] for e in events if "run_end" in e]
            self.assertEqual([run["ok"] for run in ends], [True, True, True, False, True])
            self.assertEqual([e["step"]["effort"] for e in events if "step" in e], ["low"] * 6)
            self.assertTrue(all(r["reasoning_effort"] == "low" for r in requests))
            run = ends[2]
            tool = requests[3]["messages"][-1]
            self.assertEqual(tool["tool_call_id"], "r2")
            preview = tool["content"]
            self.assertIn("bytes omitted", preview)
            self.assertEqual(run["output"], preview)
            reference = preview.splitlines()[-1]
            self.assertTrue(reference.startswith("[full output: "))
            path = Path(reference[len("[full output: "):-1])
            self.assertEqual(path.read_text(), "head" + "x" * 50000 + "tail\nresult: 3\n")
            self.assertLessEqual(len(run["output"].encode()), BUDGET)
            self.assertIn("head", run["output"])
            self.assertIn("tail", run["output"])
            self.assertIn("(result)]\n3", preview)
            self.assertEqual(events[-1]["end"]["text"], "done")
        finally:
            server.shutdown()
            server.server_close()
            thread.join()


class SessionRunSources(unittest.TestCase):
    setUp = test_loop.LoopTest.setUp
    tearDown = test_loop.LoopTest.tearDown
    invoke = test_loop.LoopTest.invoke

    def ask(self, args, session=None):
        reply = test_loop.run_call("")
        call = reply["choices"][0]["message"]["tool_calls"][0]["function"]
        call.update(name="rerun" if "base" in args else "run", arguments=json.dumps(args))
        self.replies.extend([reply, test_loop.answer("done")])
        command = ["ask", "--json"]
        if session is not None:
            command += ["--resume", session]
        result = self.invoke(*command, "Calculate")
        self.assertEqual(result.returncode, 0, result.stderr)
        events = [json.loads(line) for line in result.stdout.splitlines()]
        sid = events[0]["start"]["session_id"]
        end = next(e["run_end"] for e in events if "run_end" in e)
        wire = self.requests[-1][2]["messages"][-1]
        self.assertEqual(end["output"], wire["content"])
        self.assertNotIn("executed_source", wire)
        self.assertNotIn("run_ok", wire)
        self.assertNotIn("run_cwd",wire)
        self.assertNotIn("tool_summary",wire)
        self.assertEqual(len(self.requests[-1][2]["tools"]), 2)
        self.assertEqual(self.requests[-1][2]["tools"][1]["function"]["name"], "rerun")
        return sid, end, events

    def test_failed_source_rerun_resume_and_validation(self):
        self.env["NIB_RECORD"] = "on"
        code = 'console.log(6*7); throw new Error("bad");'
        sid, end, _ = self.ask({"code": code})
        self.assertFalse(end["ok"])
        self.assertIn("Source: 1:0 ", end["output"])
        def repair(base, old, new):
            return {"base": base, "edits": [{"old_text": old, "new_text": new}]}

        _, end, _ = self.ask(repair("1:0", '"bad"', '"again"'), sid)
        self.assertFalse(end["ok"])
        self.assertIn("Source: 3:0 ", end["output"])
        _, end, _ = self.ask(repair("3:0", 'throw new Error("again")', 'console.log("fixed")'), sid)
        self.assertTrue(end["ok"])
        self.assertEqual(end["output"], "42\nfixed")
        path = Path(self.env["NIB_HOME"]) / "sessions" / (sid + ".jsonl")
        rows = [json.loads(line) for line in path.read_text().splitlines()]
        sources = [row["source"] for row in rows if "source" in row]
        self.assertEqual(sources[0]["code"], code)
        self.assertTrue(any(s.get("base") == "3:0" and 'console.log("fixed")' in s["code"] for s in sources))
        tools = [m for row in rows for m in row["messages"] if m["role"] == "tool"]
        self.assertEqual(tools[-1]["executed_source"], 'console.log(6*7); console.log("fixed");')
        self.assertTrue(tools[-1]["run_ok"])
        replay = self.invoke("replay", sid, "--all", "--json")
        self.assertEqual(replay.returncode, 0, replay.stderr)
        report = json.loads(replay.stdout)
        self.assertEqual((report["matched"], report["divergences"]), (3, 0), report)

        for args, reason in [
            (repair("99:0", "x", "y"), "base source unavailable"),
            (repair("1:0", "", "x"), "old_text is empty"),
            (repair("1:0", "missing", "x"), "old_text did not match"),
            (repair("1:0", ";", "x"), "old_text matched more than once"),
        ]:
            _, end, events = self.ask(args, sid)
            self.assertFalse(end["ok"])
            self.assertIn(reason, end["output"])
            self.assertFalse(any("run_start" in event for event in events))
        for old, reason in [("", "is empty"), ('"bad"', "did not match"), ('"changed"', "matched more than once")]:
            args = {"base": "1:0", "edits": [
                {"old_text": '"bad"', "new_text": '"changed" + "changed"'},
                {"old_text": old, "new_text": "x"}]}
            _, end, events = self.ask(args, sid)
            self.assertIn(f"edit 2 of 2: old_text {reason}", end["output"])
            self.assertNotIn('"changed"', end["output"])
            self.assertFalse(any("run_start" in event for event in events))
        self.assertEqual([row["source"] for line in path.read_text().splitlines()
                          if "source" in (row := json.loads(line))], sources)
        foreign, end, events = self.ask(repair("1:0", '"bad"', '"foreign"'))
        self.assertFalse(end["ok"])
        self.assertIn("base source unavailable", end["output"])
        self.assertFalse(any("run_start" in event for event in events))
        other = path.with_name(foreign + ".jsonl")
        self.assertFalse(any("source" in json.loads(line) for line in other.read_text().splitlines()))

    def test_cwd_is_validated_before_run_and_rerun_preserves_resolved_directory(self):
        (self.cwd/"not-directory").write_text("fixture")
        (self.cwd/"scoped").mkdir()
        sid=None
        for invalid in ("","missing","not-directory","nul\0byte"):
            sid,end,events=self.ask({"code":"throw Error('must not execute')","cwd":invalid},sid)
            self.assertFalse(end["ok"])
            self.assertIn("cannot use Run cwd",end["output"])
            self.assertNotIn("must not execute",end["output"])
            self.assertFalse(any("run_start" in event for event in events))
        path=Path(self.env["NIB_HOME"])/"sessions"/(sid+".jsonl")
        self.assertFalse(any("source" in json.loads(line) for line in path.read_text().splitlines()))
        sid,end,_=self.ask({"code":"6*7","cwd":"scoped"},sid)
        self.assertEqual(end["output"],"result: 42")
        _,end,_=self.ask({"base":"9:0"},sid)
        self.assertEqual(end["output"],"result: 42")
        sources=[row["source"] for line in path.read_text().splitlines() if "source" in (row:=json.loads(line))]
        self.assertEqual(sources[-1]["cwd"],str((self.cwd/"scoped").resolve()))
        self.assertEqual(sources[-1]["base"],"9:0")
        (self.cwd/"scoped").rmdir()
        _,end,events=self.ask({"base":"11:0"},sid)
        self.assertFalse(end["ok"])
        self.assertIn("cannot use Run cwd",end["output"])
        self.assertFalse(any("run_start" in event for event in events))

    def test_uncommitted_source_and_overlapping_edits_are_not_executed(self):
        sid,end,_=self.ask({"code":"'aaa'"})
        self.assertEqual(end["output"],'result: "aaa"')
        path=Path(self.env["NIB_HOME"])/"sessions"/(sid+".jsonl")
        # A durable Run start is not a completed Step.
        with path.open("a") as stream:
            stream.write(json.dumps({"source":{"step":3,"run":0,"code":"42","failed":False},
                                     "from":0,"messages":[]})+"\n")
        _,end,events=self.ask({"base":"3:0"},sid)
        self.assertIn("base source unavailable",end["output"])
        self.assertFalse(any("run_start" in event for event in events))
        _,end,events=self.ask({"base":"1:0","edits":[{"old_text":"aa","new_text":"b"}]},sid)
        self.assertIn("old_text matched more than once",end["output"])
        self.assertFalse(any("run_start" in event for event in events))

class CodexRun(unittest.TestCase):
    def test_legacy_run_and_rerun_on_both_codex_tool_forms(self):
        for custom in (False, True):
            with self.subTest(custom=custom):
                mock,cwd,env=protocols.Protocols.setup_mock(self,"codex","normal",custom,"sse","gpt-6.1-terra")
                mock.step_codes=[
                    "1",
                    '// @run: {"effort":"low"}\n2' if custom else {"code":"2","effort":"low"},
                    '// @run: {"effort":"low"}\n3',
                    'throw new Error("fixture")',
                    {"base":"4:0","edits":[{"old_text":'throw new Error("fixture")',"new_text":"5"}]},
                ]
                result=subprocess.run([str(BIN),"ask","--json","--effort","high","Calculate"],cwd=cwd,env=env,capture_output=True,text=True,timeout=20)
                self.assertEqual(result.returncode,0,result.stderr)
                self.assertFalse(mock.errors,mock.errors)
                events=[json.loads(line) for line in result.stdout.splitlines()]
                runs=[e["run_end"] for e in events if "run_end" in e]
                self.assertEqual([r["ok"] for r in runs],[True,True,True,False,True])
                self.assertEqual([r["output"] for r in runs[:3]],["result: 1","result: 2","result: 3"])
                self.assertIn("Source: 4:0 ",runs[3]["output"])
                self.assertEqual(runs[4]["output"],"result: 5")
                self.assertEqual(events[-1]["end"]["steps"],6)
                for _,_,body in mock.posts:
                    self.assertEqual(body["reasoning"]["effort"],"high")
                    self.assertEqual([t["name"] for t in body["tools"]],["run","rerun"])
                    self.assertEqual([t["type"] for t in body["tools"]],["custom" if custom else "function","function"])
                    self.assertNotIn("effort",json.dumps(body["tools"]))
                    self.assertNotIn("executed_source",json.dumps(body["input"]))
                for (_,_,body),run in zip(mock.posts[1:],runs):
                    outputs=[item["output"] for item in body["input"] if item.get("type","").endswith("_call_output")]
                    self.assertEqual(outputs[-1],run["output"])

class BenchmarkArtifacts(unittest.TestCase):
    def example(self, name):
        binary=BIN.parent/"examples"/(name+BIN.suffix)
        result=subprocess.run([str(binary),"--smoke"],capture_output=True,text=True,timeout=30)
        self.assertEqual(result.returncode,0,result.stderr)
        return result.stdout

    def test_native_recorder_benchmark_measures_real_capture(self):
        rows=[json.loads(line) for line in self.example("bench_record").splitlines()]
        self.assertEqual(len(rows),16)
        by_key={(r["size"],r["enabled"],r["duplicate"],r["cold"]):r for r in rows}
        self.assertEqual(len(by_key),16)
        for (size,enabled,duplicate,cold),row in by_key.items():
            self.assertEqual(row["calls"],128 if size==128 else 16)
            self.assertGreater(row["ns"],0)
            self.assertEqual(len(row["buffer_sha256"]),64)
            if enabled:
                self.assertGreater(row["allocations"],0)
                self.assertGreater(row["allocated_bytes"],0)
                self.assertGreater(row["recorded_bytes"],0)
                self.assertEqual(row["buffer_sha256"],by_key[(size,enabled,duplicate,not cold)]["buffer_sha256"])
                if duplicate:
                    self.assertLess(row["recorded_bytes"],by_key[(size,True,False,cold)]["recorded_bytes"])
            else:
                self.assertEqual([row[x] for x in ("allocations","allocated_bytes","resizes","recorded_bytes")],[0,0,0,0])

    def test_native_scheduler_benchmark_emits_validated_trace(self):
        with tempfile.TemporaryDirectory() as directory:
            path=Path(directory)/"scheduler.jsonl"
            path.write_text(self.example("bench_scheduler"))
            rows=[json.loads(line) for line in path.read_text().splitlines()]
            data=bench.aggregate(path,1)
        self.assertEqual(len(data["runs"]),16)
        self.assertEqual(len(rows),17)
        for row in rows[1:]:
            if row["traced"] and row["workload"]=="mixed":
                for slot in row["slots"][:4]:
                    self.assertGreaterEqual(slot["tool_end"]-slot["tool_begin"],20_000_000)


if __name__ == "__main__":
    unittest.main()
