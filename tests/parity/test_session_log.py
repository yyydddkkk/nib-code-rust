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
import test_provider_protocols as protocols
import test_session_compat as compat
import test_session_metrics as metrics
import test_stats as stats_tests
import test_stats_db as stats_db_tests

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
        # The runtime presents a bounded human-readable preview, while the
        # model history and durable record retain the exact structured result.
        recorded = json.loads(step["messages"][-1]["content"])
        self.assertTrue(recorded["ok"])
        self.assertEqual(recorded["value"], "42")
        self.assertEqual(next(e["run_end"]["output"] for e in events if "run_end" in e), "result: 42")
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
        self.assertNotIn("content",step["messages"][1])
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
        self.assertEqual(recorded["reasoning"]["provider"],"chat_completions")
        self.assertNotIn("model",recorded["reasoning"])
        self.assertNotIn("reasoning_content",recorded)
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

    def test_full_history_snapshot_does_not_bill_steps_twice(self):
        self.replies.append(answer("old answer"));events=self.ask("one")
        path=self.path(events);rows=self.records(path)
        system=rows[0]["messages"][0]
        snapshot=[system,{"role":"user","content":"Earlier session summary:\ncompacted"},{"role":"assistant","content":"retained","step_effort":{"effort":"low","source":"legacy"}}]
        with path.open("a") as fp:fp.write(json.dumps({"from":0,"messages":snapshot,"context_tokens":80})+"\n")
        self.replies.append(answer("new answer"));self.ask("--resume",path.stem,"next")
        wire=self.requests[-1][2]["messages"]
        self.assertEqual(wire,chat_wire(snapshot)+[{"role":"user","content":"next"}])
        self.assertNotIn("old answer",json.dumps(wire))
        self.assertEqual(self.records(path)[-1]["from"],len(snapshot))
        self.assertEqual(len([r for r in self.records(path) if "model_ms" in r]),2)
        self.replies.append(400);self.ask("--resume",path.stem,"failed",ok=False)
        self.assertEqual(self.records(path)[-1]["diagnostic"]["step"],3)

    @unittest.skipUnless(os.name=="posix","POSIX native Session lock")
    def test_locked_session_rejects_resume_without_mutating_history(self):
        import fcntl
        self.replies.append(answer("first"));events=self.ask("one")
        path=self.path(events);before=path.read_bytes();count=len(self.requests)
        with path.open("rb") as locked:
            fcntl.flock(locked,fcntl.LOCK_EX|fcntl.LOCK_NB)
            result=self.invoke("ask","--json","--resume",path.stem,"locked")
            self.assertNotEqual(result.returncode,0)
            self.assertIn("locked",(result.stdout+result.stderr).lower())
            self.assertEqual(len(self.requests),count)
            self.assertEqual(path.read_bytes(),before)
        self.replies.append(answer("available"));events=self.ask("--resume",path.stem,"unlocked")
        self.assertEqual(events[-1]["end"]["text"],"available")


class ProtocolRecordTests(unittest.TestCase):
    setup_mock=protocols.Protocols.setup_mock
    execute=protocols.Protocols.execute

    def path(self,mock,events):
        return mock.home/"sessions"/(events[0]["start"]["session_id"]+".jsonl")

    def rows(self,mock,events):
        return [json.loads(line) for line in self.path(mock,events).read_text().splitlines()]

    def steps(self,mock,events):
        return [row for row in self.rows(mock,events) if "model_ms" in row]

    def assert_input(self,step,body):
        self.assertEqual(step["input_items"],len(body["input"]))
        self.assertEqual(step["input_bytes"],len(json.dumps(body["input"],ensure_ascii=False,separators=(",",":")).encode()))
        self.assertEqual(step["incremental"],"previous_response_id" in body)

    def test_websocket_record_transport_incremental_and_stats_consumption(self):
        mock,events=self.execute("codex",custom=True,transport="websocket")
        steps=self.steps(mock,events)
        self.assertEqual([s["incremental"] for s in steps],[False,True])
        self.assertEqual(steps[0]["full_reason"],"first_request")
        self.assertNotIn("full_reason",steps[1])
        for step,body in zip(steps,mock.frames):
            self.assertEqual(step["transport"],"websocket")
            self.assertLessEqual(step["first_data_ms"],step["model_ms"])
            self.assert_input(step,body)
            self.assertEqual(step["model_attempts"][0]["incremental"],step["incremental"])
        report=json.loads(subprocess.check_output([sys.executable,str(ROOT/"scripts/stats.py"),str(self.path(mock,events)),"--json"]))
        self.assertEqual(report["overall"]["steps"],2)
        sys.path.insert(0,str(ROOT/"scripts"));import stats_db
        with stats_db.open_database(mock.home/"transport.db") as connection:
            self.assertEqual(stats_db.import_session(connection,self.path(mock,events)),"imported")
            actual=connection.execute("select transport,incremental,full_reason,input_items,input_bytes from steps order by step").fetchall()
            self.assertEqual(actual,[("websocket",int(s["incremental"]),s.get("full_reason"),s["input_items"],s["input_bytes"]) for s in steps])

    def test_websocket_records_fallback_once_and_retains_sticky_metadata(self):
        for mode,reason in [("fallback-step","WebSocketProtocol"),("fallback-visible","WebSocketProtocol"),("previous-missing","previous_response_not_found")]:
            with self.subTest(mode=mode):
                mock,events=self.execute("codex",custom=True,transport="websocket",mode=mode)
                rows=self.rows(mock,events);steps=[r for r in rows if "model_ms" in r]
                fallback,=[r for r in rows if r.get("transport_fallback") and "model_ms" not in r]
                self.assertEqual(fallback["transport_fallback"],reason)
                self.assertLessEqual(fallback["transport_fallback_at"],steps[-1]["at"])
                self.assertEqual(steps[-1]["transport_fallback"],reason)
                self.assertEqual(steps[-1]["transport_fallback_at"],fallback["transport_fallback_at"])
                if mode=="previous-missing":
                    self.assertEqual(steps[-1]["full_reason"],"previous_response_not_found")
                    self.assertEqual(steps[-1]["transport"],"websocket")
                    self.assert_input(steps[-1],mock.frames[-1])
                else:
                    self.assertTrue(all(s["transport"]=="sse" and s["full_reason"]=="sse_fallback" for s in steps))
                    self.assertTrue(all(s["transport_fallback_at"]==fallback["transport_fallback_at"] for s in steps))
                    if mode=="fallback-visible":
                        attempts=steps[-1]["model_attempts"]
                        self.assertEqual([a["transport"] for a in attempts],["websocket","sse"])
                        self.assertEqual(attempts[0]["error_name"],"WebSocketFallback")
                        self.assertEqual(attempts[0]["fallback_at"],fallback["transport_fallback_at"])

    def test_websocket_record_full_reason_reconnect_and_terminal_diagnostics(self):
        for mode,reason in [("unsupported","unsupported_output"),("idle-partial","connection_closed"),("stale-after-send","reconnect"),("disconnect","reconnect"),("invalid-response","reconnect")]:
            with self.subTest(mode=mode):
                mock,events=self.execute("codex",custom=True,transport="websocket",mode=mode,overrides={"NIB_STREAM_IDLE_TIMEOUT_S":"1"})
                step=self.steps(mock,events)[-1]
                self.assertEqual(step["full_reason"],reason)
                self.assertFalse(step["incremental"])
                self.assert_input(step,mock.frames[-1])
                if mode in ("stale-after-send","disconnect","invalid-response"):
                    self.assertEqual(step["attempts"],2)
                    error=step["model_attempts"][0]
                    self.assertEqual(error["error_name"],{"stale-after-send":"WebSocketClosed","disconnect":"EndOfStream","invalid-response":"InvalidResponse"}[mode])
                    if mode=="invalid-response":
                        self.assertIn("output_index=300",error["detail"])
                        self.assertIn("output_item.done",error["detail"])
                else:self.assertEqual(step["attempts"],1)

    def test_legacy_custom_reasoning_resolves_by_recorded_service_and_protocol(self):
        for endpoint,protocol,raw in [("chat","chat_completions","[reasoning text, not JSON items]"),("openai","responses",json.dumps([{"type":"reasoning","encrypted_content":"synthetic-opaque"}]))]:
            with self.subTest(protocol=protocol):
                mock,cwd,env=self.setup_mock(endpoint,"normal",False,"sse","local-model")
                home=Path(cwd);directory=home/"sessions";directory.mkdir()
                base=env.pop("NIB_BASE_URL");env.pop("NIB_MODEL");env.pop("NIB_API_KEY")
                (home/"config.toml").write_text(f'[providers.site]\nprotocol="{protocol}"\nbase_url="{base}"\nmodel="local-model"\ncontext_window=128000\n')
                env["NIB_PROVIDER"]="site"
                sid="a"*32;path=directory/(sid+".jsonl")
                header={"provider":"custom","custom_provider":"site","model":"local-model","cwd":cwd,"messages":[{"role":"system","content":"frozen"}]}
                step={"from":1,"model":"local-model","effort":"low","messages":[{"role":"user","content":"one"},{"role":"assistant","content":"before","reasoning":{"provider":"custom","model":"local-model","data":raw}}]}
                path.write_text(json.dumps(header)+"\n"+json.dumps(step)+"\n")
                mock.step_codes=[]
                result=subprocess.run([str(protocols.BIN),"ask","--json","--resume",sid,"next"],cwd=cwd,env=env,capture_output=True,text=True,timeout=15)
                self.assertEqual(result.returncode,0,result.stdout+result.stderr)
                body=mock.posts[-1][2]
                if protocol=="chat_completions":self.assertEqual(next(m for m in body["messages"] if m["role"]=="assistant")["reasoning_content"],raw)
                else:self.assertEqual(next(m for m in body["input"] if m.get("type")=="reasoning")["encrypted_content"],"synthetic-opaque")
                result=subprocess.run([str(protocols.BIN),"ask","--json","fresh"],cwd=cwd,env=env,capture_output=True,text=True,timeout=15)
                self.assertEqual(result.returncode,0,result.stderr)
                fresh=json.loads(result.stdout.splitlines()[0])["start"]["session_id"]
                new=json.loads((directory/(fresh+".jsonl")).read_text().splitlines()[0])
                self.assertEqual((new["provider"],new["custom_provider"]),("custom","site"))

    def test_legacy_effort_source_fields_do_not_affect_new_step(self):
        for provider in ("chat","codex"):
            mock,cwd,env=self.setup_mock(provider,"normal",False,"sse",None)
            if provider=="chat":env["NIB_PROVIDER"]="chat_completions"
            def ask(*args):
                result=subprocess.run([str(protocols.BIN),"ask","--json",*args],cwd=cwd,env=env,capture_output=True,text=True,timeout=20)
                self.assertEqual(result.returncode,0,result.stdout+result.stderr)
                return [json.loads(line) for line in result.stdout.splitlines()]
            events=ask("--effort","high","first")
            path=self.path(mock,events);rows=self.rows(mock,events)
            for row in rows:
                if "effort" in row:row.update(effort_source="model",effort_downgraded=True)
                for message in row.get("messages",[]):
                    if message["role"]=="assistant":message["step_effort"]={"effort":"low","source":"guard"}
            path.write_text("".join(json.dumps(row)+"\n" for row in rows))
            before=path.read_bytes()
            events=ask("--resume",path.stem,"--effort","high","again")
            self.assertEqual([e["step"] for e in events if "step" in e],[{"n":1,"effort":"high"}])
            self.assertEqual(events[-1]["end"]["text"],"mock answer")
            self.assertTrue(path.read_bytes().startswith(before))
            body=mock.posts[-1][2]
            for key in ("step_effort","effort_source","effort_downgraded"):self.assertNotIn(key,json.dumps(body))

    def test_old_rust_native_opaque_log_and_zig_historical_effort_remain_readable(self):
        for provider in ("openai","anthropic"):
            mock,cwd,env=self.setup_mock(provider,"normal",False,"sse",None)
            home=Path(cwd);directory=home/"sessions";directory.mkdir();sid="d"*32
            mock.step_codes=[] if provider=="openai" else None
            protocol="responses" if provider=="openai" else "anthropic_messages"
            header={"provider":provider,"model":env["NIB_MODEL"],"cwd":cwd,"messages":[{"role":"system","content":"frozen"}]}
            if provider=="openai":
                message={"role":"assistant","content":"prior","reasoning_content":"display-only text","continuation":{"provider":"openai","model":env["NIB_MODEL"],"protocol":protocol,"items":[{"type":"reasoning","encrypted_content":"old-native-opaque"}],"effort":"high","includes_output":False}}
                histories=[message]
            else:
                histories=[{"role":"assistant","tool_calls":[{"id":"old-run","type":"function","function":{"name":"run","arguments":"{\"code\":\"1\"}"}}]},{"role":"tool","tool_call_id":"old-run","content":"old result"}]
            step={"from":1,"model":env["NIB_MODEL"],"effort":"low","messages":[{"role":"user","content":"old"}]+histories}
            path=directory/(sid+".jsonl");path.write_text(json.dumps(header)+"\n"+json.dumps(step)+"\n")
            result=subprocess.run([str(protocols.BIN),"ask","--json","--resume",sid,"--effort","high","new"],cwd=cwd,env=env,capture_output=True,text=True,timeout=15)
            self.assertEqual(result.returncode,0,result.stdout+result.stderr)
            body=mock.posts[0][2]
            if provider=="openai":
                self.assertTrue(any(m.get("encrypted_content")=="old-native-opaque" for m in body["input"]))
                self.assertNotIn("display-only text",json.dumps(body))
            else:
                self.assertTrue(any(m.get("output_config")=={"effort":"low"} for m in body["messages"][:-1]))
                self.assertEqual(body["messages"][-1]["output_config"],{"effort":"high"})

# These actual persisted-record and unchanged pinned statistics suites are
# part of the Session-log gate, not merely evidence paths in the case map.
SessionCompatTest=compat.SessionCompatTest
SessionMetrics=metrics.SessionMetrics
CodexMetrics=metrics.CodexMetrics
StatsTest=stats_tests.StatsTest
TransportTests=stats_tests.TransportTests
StatsDatabaseTest=stats_db_tests.StatsDatabaseTest


if __name__ == "__main__":
    unittest.main()
