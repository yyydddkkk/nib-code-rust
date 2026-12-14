"""Offline background record fixtures, not end-to-end agent execution parity.

Build cargo build --locked --example background_fixture in this worktree.
The fixture executable links the same nib library as the worktree binary;
it deliberately does not register a production CLI command or host tools.
"""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0,str(ROOT/"tests"))
import test_loop
import test_provider_protocols as protocols
import test_provider_streaming as streaming
BIN = Path(os.environ.get("NIB_BACKGROUND_TEST_BIN",
                          ROOT / "target/debug/examples/background_fixture")).resolve()


def records(*items):
    return "".join(json.dumps(item, ensure_ascii=False) + "\n" for item in items)


def start(id, kind):
    return {"background": {"id": id, "kind": kind, "state": "started"}}


class BackgroundTest(unittest.TestCase):
    def invoke(self, mode, text="", ok=True):
        with tempfile.TemporaryDirectory(prefix="nib-bg-") as temporary:
            root = Path(temporary)
            env = {key: value for key, value in os.environ.items()
                   if not key.startswith(("NIB_", "OPENAI_", "CODEX_", "ANTHROPIC_", "DEEPSEEK_"))}
            env.update(HOME=str(root), USERPROFILE=str(root),
                       NIB_HOME=str(root / "nib"), CODEX_HOME=str(root / "codex"))
            result = subprocess.run([str(BIN), mode], input=text, text=True,
                                    capture_output=True, env=env, cwd=root, timeout=10)
            self.assertEqual(result.returncode == 0, ok, result.stdout + result.stderr)
            self.assertFalse((root / "nib").exists())
            self.assertFalse((root / "codex").exists())
            return json.loads(result.stdout) if ok else result.stderr

    def test_detached_survives_normal_turn_and_stop_is_idempotent(self):
        result = self.invoke("lifecycle")
        self.assertEqual([event["id"] for event in result["starts"]], ["a1", "b1", "r1"])
        self.assertTrue(all(event["state"] == "started" for event in result["starts"]))
        self.assertEqual(result["blocked"], ["a1"])
        self.assertTrue(result["survives"])
        self.assertTrue(result["blank_rejected"])
        self.assertTrue(result["unknown_rejected"])
        self.assertEqual(result["stop"], {"id": "b1", "stopped": True,
                                         "reason": "mock requested cancellation"})
        self.assertEqual(result["notice"], "Task canceled; unfinished validation has no passing result. Restarting repeats its work.")
        self.assertFalse(result["repeat"]["stopped"])
        self.assertIsNone(result["repeat_notice"])

    def test_failed_receiver_carries_bytes_and_fold_charges_next_step(self):
        result = self.invoke("lifecycle")
        insert = result["insert"]
        self.assertNotIn("output_bytes", insert)
        self.assertEqual([m["background_id"] for m in insert["messages"]], ["a1", "b1"])
        self.assertEqual([m["background_ok"] for m in insert["messages"]], [True, False])
        self.assertTrue(result["failed"])
        for message, delivery in zip(insert["messages"], insert["deliveries"], strict=True):
            self.assertEqual(message["source"], "background")
            self.assertEqual(message["role"], "user")
            self.assertEqual(delivery["via"], "insert")
            self.assertEqual(delivery["output_bytes"], len(message["content"].encode("utf-8")))
            self.assertEqual(delivery["event"]["id"], message["background_id"])
        folded = result["fold"]
        self.assertEqual(folded["output_bytes"], 5 + sum(d["output_bytes"] for d in insert["deliveries"]))
        self.assertEqual(folded["fold_text"], "\n\n[background run r1 finished]\nfold")
        self.assertEqual(folded["messages"], [])
        self.assertEqual(folded["deliveries"][0]["via"], "fold")
        fold_bytes = len(folded["fold_text"][2:].encode("utf-8"))
        self.assertEqual(folded["deliveries"][0]["output_bytes"], fold_bytes)
        self.assertEqual(result["later"]["output_bytes"], 7 + fold_bytes)
        self.assertEqual(result["last"]["output_bytes"], 9)
        self.assertEqual(result["later"]["deliveries"], [])
        self.assertEqual(result["last"]["deliveries"], [])

    def test_resume_legacy_same_id_pairs_and_missing_terminal_repair(self):
        header = records({"from": 0, "messages": [{"role": "system", "content": "s"}]},
                         start("a1", "agent"), start("b7", "bash"), start("a1", "agent"),
                         {"agent_session": {"id": "a1", "session": "child", "fork": True}},
                         {"from": 1, "messages": [{"role": "user", "content": "你好🙂",
                          "source": "background", "background_id": "a1", "background_ok": True}]},
                         {"from": 2, "messages": [], "calls": [{"id": "r8"}],
                          "task_ids": {"agent": 201, "bash": 8, "run": 7}})
        result = self.invoke("recover", header)
        self.assertEqual(result["ids"], {"agent": 201, "bash": 8, "run": 8})
        self.assertEqual(result["agent_sessions"], [{"id": "a1", "session": "child", "fork": True}])
        self.assertEqual(result["pending_bytes"], 10)
        self.assertEqual(result["repairs"], [{"background": {"id": "a1", "kind": "agent",
                                                              "state": "finished", "ok": True}}])
        lost = result["lost"]
        self.assertEqual([m["content"] for m in lost["messages"]],
                         ["[background bash b7 lost: process ended]",
                          "[background agent a1 lost: process ended]"])
        self.assertTrue(all("background_ok" not in m for m in lost["messages"]))
        self.assertEqual([d["event"]["state"] for d in lost["deliveries"]], ["lost", "lost"])
        once = header + records(*result["repairs"],
                                {"from": 2, "messages": lost["messages"], "deliveries": lost["deliveries"]})
        restored = self.invoke("recover", once)
        self.assertEqual(restored["lost"]["messages"], [])
        self.assertEqual(restored["repairs"], [])
        self.assertEqual(restored["pending_bytes"], 10 + sum(d["output_bytes"] for d in lost["deliveries"]))
        charged = self.invoke("recover", once + records({"from": 4, "model_ms": 0, "messages": [], "deliveries": []}))
        self.assertEqual(charged["pending_bytes"], 0)

    def test_torn_structured_commit_never_settles_and_wait_not_rebilled(self):
        header = records({"messages": [{"role": "system", "content": "s"}]},
                         start("r1", "run"))
        terminal = {"event": {"id": "r1", "kind": "run", "state": "finished", "ok": True,
                              "completion": {"run_index": 0, "output": "original"}},
                    "via": "wait", "output_bytes": 50}
        step = {"from": 1, "messages": [], "model_ms": 0, "deliveries": [terminal]}
        torn = self.invoke("recover", header + json.dumps(step))
        self.assertTrue(torn["needs_repair"])
        self.assertEqual(torn["lost"]["messages"][0]["background_id"], "r1")
        full = self.invoke("recover", header + records(step))
        self.assertFalse(full["needs_repair"])
        self.assertEqual(full["lost"]["deliveries"], [])
        self.assertEqual(full["pending_bytes"], 0)
        self.assertIn("unrepaired", self.invoke("recover", header + "{\n" + records(step), ok=False))
        repaired = self.invoke("recover", header + "{\n" + records({"repair": True}, step))
        self.assertEqual(repaired["lost"]["deliveries"], [])


class SessionRecovery(unittest.TestCase):
    setUp=test_loop.LoopTest.setUp
    tearDown=test_loop.LoopTest.tearDown
    invoke=test_loop.LoopTest.invoke

    def test_actual_resume_recovers_lost_and_completed_queued_results_and_bills_once(self):
        self.replies.append(test_loop.answer("first"))
        initial=self.invoke("ask","--json","first")
        self.assertEqual(initial.returncode,0,initial.stderr)
        sid=json.loads(initial.stdout.splitlines()[0])["start"]["session_id"]
        main=Path(self.env["NIB_HOME"])/"sessions"/(sid+".jsonl")
        rows=[json.loads(line) for line in main.read_text().splitlines()]
        last=rows[-1]
        offset=last["from"]+len(last["messages"])
        done="[background run r8 finished]\ncompleted"
        with main.open("a") as file:
            file.write(records(start("b7","bash"),start("r8","run"),
                {"background":{"id":"r8","kind":"run","state":"finished","ok":True,"result":done}},
                start("a1","agent"),
                {"from":offset,"messages":[{"role":"user","content":"你好🙂","source":"background","background_id":"a1","background_kind":"agent","background_ok":True}]}))
        self.replies.append(test_loop.answer("recovered"))
        result=self.invoke("ask","--json","--resume",sid,"resume")
        self.assertEqual(result.returncode,0,result.stdout+result.stderr)
        messages=self.requests[-1][2]["messages"]
        for text in ("你好🙂","[background bash b7 lost: process ended]",done):
            self.assertEqual(sum(m.get("content")==text for m in messages),1)
        self.assertFalse(any("background_id" in m or "source" in m for m in messages))
        rows=[json.loads(line) for line in main.read_text().splitlines()]
        self.assertTrue(any(row.get("background",{}).get("id")=="a1" and row["background"]["state"]=="finished" for row in rows))
        step=next(row for row in reversed(rows) if "model_ms" in row)
        expected=10+len("[background bash b7 lost: process ended]".encode())+len(done.encode())
        self.assertEqual(step["output_bytes"],expected)
        self.replies.append(test_loop.answer("again"))
        again=self.invoke("ask","--json","--resume",sid,"again")
        self.assertEqual(again.returncode,0,again.stderr)
        self.assertEqual(sum(m.get("content")==done for m in self.requests[-1][2]["messages"]),1)
        rows=[json.loads(line) for line in main.read_text().splitlines()]
        self.assertEqual(next(row for row in reversed(rows) if "model_ms" in row)["output_bytes"],0)


class ToolFreeQueries(unittest.TestCase):
    setUp=test_loop.LoopTest.setUp
    tearDown=test_loop.LoopTest.tearDown
    invoke=test_loop.LoopTest.invoke

    @staticmethod
    def billed(text,prompt=11,completion=3):
        reply=test_loop.answer(text)
        reply["usage"]={"prompt_tokens":prompt,"completion_tokens":completion}
        return reply

    def test_chat_tool_free_query_isolated_prompt_and_actual_usage(self):
        self.replies.extend([test_loop.run_call('await tools.llm({prompt:"query fixture",input:"data"})'),
                             self.billed("reply:data"),test_loop.answer("done")])
        result=self.invoke("ask","--json","MUST_NOT_LEAK")
        self.assertEqual(result.returncode,0,result.stdout+result.stderr)
        self.assertEqual(len(self.requests),3)
        query=self.requests[1][2]
        self.assertFalse(query.get("tools"))
        self.assertTrue(query["prompt_cache_key"].endswith(":llm"))
        self.assertNotIn("MUST_NOT_LEAK",json.dumps(query))
        self.assertEqual([m["content"] for m in query["messages"]][1:],["query fixture","data"])
        events=[json.loads(line) for line in result.stdout.splitlines()]
        run=next(e["run_end"] for e in events if "run_end" in e)
        value=json.loads(run["output"].removeprefix("result: "))
        self.assertEqual(value["text"],"reply:data")
        self.assertIsNone(value["data"])
        self.assertEqual(value["usage"]["prompt_tokens"],11)
        self.assertEqual(events[-1]["end"]["usage"]["prompt_tokens"],11)
        self.assertEqual(events[-1]["end"]["timing"]["llm_calls"],1)

    def test_json_retry_bills_completed_attempts_and_admission_limits(self):
        self.env.update(NIB_PROVIDER="chat_completions",NIB_CONTEXT_WINDOW="128000")
        home=Path(self.env["NIB_HOME"]);home.mkdir()
        (home/"config.toml").write_text("[limits]\nllm_calls_per_run=1\nllm_input_kib=1\n")
        code="""const over=await tools.llm({prompt:"x".repeat(1025)}).then(()=>false,e=>e.message.includes("exceeds"));
const result=await tools.llm({prompt:"schema",schema:{type:"object",properties:{n:{type:"integer"}},required:["n"]}});
const limited=await tools.llm({prompt:"second"}).then(()=>false,e=>e.message.includes("limit"));
({over,result,limited})"""
        self.replies.extend([test_loop.run_call(code),self.billed("not json"),self.billed('{"n":7}'),test_loop.answer("done")])
        result=self.invoke("ask","--json","schema query")
        self.assertEqual(result.returncode,0,result.stdout+result.stderr)
        self.assertEqual(len(self.requests),4)
        for _,_,body in self.requests[1:3]:self.assertEqual(body["response_format"],{"type":"json_object"})
        events=[json.loads(line) for line in result.stdout.splitlines()]
        run=next(e["run_end"]["output"] for e in events if "run_end" in e)
        value=json.loads(run.removeprefix("result: "))
        self.assertTrue(value["over"] and value["limited"])
        self.assertEqual(value["result"]["data"],{"n":7})
        self.assertEqual(value["result"]["usage"]["prompt_tokens"],22)
        self.assertEqual(events[-1]["end"]["usage"]["prompt_tokens"],22)
        self.assertEqual(events[-1]["end"]["timing"]["llm_calls"],1)

    def test_json_retry_exhaustion_keeps_input_and_bills_one_failed_call(self):
        data = '  raw\n"🙂"\t '
        code = ('await tools.llm({prompt:"extract",schema:{},input:' + json.dumps(data) +
                '}).then(()=>({resolved:true}), e=>({rejected:true,message:e.message}))')
        marker = "LLM_BAD_JSON_json_twice "
        prefix = marker + "x" * (511 - len(marker))
        self.replies.extend([test_loop.run_call(code), self.billed('{"n":', 7, 2),
                             self.billed(prefix + "🙂tail", 13, 5), test_loop.answer("done")])
        result = self.invoke("ask", "--json", "schema query")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(len(self.requests), 4)
        prompt = "extract\n\nReturn only valid JSON matching this JSON Schema, without Markdown fences: {}"
        correction = "JSON parsing failed: UnexpectedEndOfInput. Return only valid JSON matching the schema."
        for (_, _, body), expected in zip(self.requests[1:3], [prompt, prompt + "\n\n" + correction]):
            self.assertFalse(body.get("tools"))
            self.assertEqual(body["response_format"], {"type": "json_object"})
            self.assertEqual(body["messages"][1:], [{"role": "user", "content": expected},
                                                   {"role": "user", "content": data}])
        events = [json.loads(line) for line in result.stdout.splitlines()]
        run = next(e["run_end"]["output"] for e in events if "run_end" in e)
        value = json.loads(run.removeprefix("result: "))
        self.assertEqual(value, {"rejected": True, "message":
            "llm: llm invalid JSON after 2 attempts (SyntaxError); raw output: " + prefix + "…"})
        end = events[-1]["end"]
        self.assertEqual(end["timing"]["llm_calls"], 1)
        self.assertEqual(end["usage"]["prompt_tokens"], 20)
        self.assertEqual(end["usage"]["completion_tokens"], 7)
        session = Path(self.env["NIB_HOME"]) / "sessions" / (events[0]["start"]["session_id"] + ".jsonl")
        calls = [call for line in session.read_text().splitlines() for call in json.loads(line).get("calls", [])]
        self.assertEqual([(call["name"], call["ok"]) for call in calls], [("llm", False)])

    def test_json_retry_exact_512_bytes_preserves_final_utf8_without_ellipsis(self):
        raw = "x" * 508 + "🙂"
        self.assertEqual(len(raw.encode()), 512)
        code = 'await tools.llm({prompt:"extract",schema:{}}).catch(e=>({error:e.message}))'
        self.replies.extend([test_loop.run_call(code), self.billed("first invalid"),
                             self.billed(raw), test_loop.answer("done")])
        result = self.invoke("ask", "--json", "schema query")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(len(self.requests), 4)
        events = [json.loads(line) for line in result.stdout.splitlines()]
        run = next(e["run_end"]["output"] for e in events if "run_end" in e)
        self.assertEqual(json.loads(run.removeprefix("result: ")), {
            "error": "llm: llm invalid JSON after 2 attempts (SyntaxError); raw output: " + raw})

    def test_codex_json_retry_masks_credentials_before_clipping_without_input(self):
        mock, cwd, env = protocols.Protocols.setup_mock(self, "codex", "normal", False, "sse", "gpt-6.1-terra")
        mock.step_codes = ['await tools.llm({prompt:"extract",schema:{}}).catch(e=>e.message)']
        prefix = "bad " + protocols.ACCOUNT + " "
        raw = prefix.ljust(508, "x") + protocols.KEY + "tail"
        mock.query_replies = ["invalid", raw]
        result = subprocess.run([str(test_loop.BIN), "ask", "--json", "schema query"],
                                cwd=cwd, env=env, capture_output=True, text=True, timeout=20)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(mock.errors, mock.errors)
        self.assertEqual(len(mock.posts), 4)
        for _, _, body in mock.posts[1:3]:
            self.assertFalse(body.get("tools"))
            self.assertFalse(any(item["role"] == "user" for item in body["input"]))
        first, retry = [body["input"] for _, _, body in mock.posts[1:3]]
        self.assertEqual(retry, first + [{"role": "developer", "content":
            "JSON parsing failed: SyntaxError. Return only valid JSON matching the schema."}])
        events = [json.loads(line) for line in result.stdout.splitlines()]
        run = next(e["run_end"]["output"] for e in events if "run_end" in e)
        masked = raw.replace(protocols.ACCOUNT, "[redacted]").replace(protocols.KEY, "[redacted]")
        self.assertIn("raw output: " + masked[:512] + "…", run)
        for secret in (protocols.ACCOUNT, protocols.KEY):
            self.assertNotIn(secret, result.stdout + result.stderr)

    def test_codex_strict_schema_and_developer_prompt_without_parent_tools(self):
        mock,cwd,env=protocols.Protocols.setup_mock(self,"codex","normal",False,"sse","gpt-6.1-terra")
        schema={"type":"object","properties":{"n":{"type":"integer"}},"required":["n"],"additionalProperties":False}
        mock.step_codes=['await tools.llm({prompt:"query fixture",input:"data",schema:'+json.dumps(schema)+'})']
        mock.query_replies=["invalid",'{"n":7}']
        result=subprocess.run([str(test_loop.BIN),"ask","--json","MUST_NOT_LEAK"],cwd=cwd,env=env,capture_output=True,text=True,timeout=20)
        self.assertEqual(result.returncode,0,result.stdout+result.stderr)
        self.assertFalse(mock.errors,mock.errors)
        self.assertEqual(len(mock.posts),4)
        for attempt, (_,_,body) in enumerate(mock.posts[1:3]):
            items = body["input"]
            self.assertEqual(items[-1], {"role":"user", "content":"data"})
            if attempt:
                self.assertEqual(items[:-2], mock.posts[1][2]["input"][:-1])
                self.assertEqual(items[-2], {"role":"developer", "content":
                    "JSON parsing failed: SyntaxError. Return only valid JSON matching the schema."})
            else:
                self.assertEqual(items[-3], {"role":"developer", "content":"query fixture"})
                self.assertEqual(items[-2]["role"], "developer")
                constraint = "Return only valid JSON matching this JSON Schema, without Markdown fences: "
                self.assertTrue(items[-2]["content"].startswith(constraint))
                self.assertEqual(json.loads(items[-2]["content"][len(constraint):]), schema)
            self.assertEqual(body["text"]["format"]["type"], "json_schema")
            self.assertEqual(body["text"]["format"]["name"], "result")
            self.assertFalse(body.get("tools"))
            self.assertTrue(body["prompt_cache_key"].endswith(":llm"))
            self.assertNotIn("MUST_NOT_LEAK",json.dumps(body))
            self.assertEqual(body["text"]["format"]["schema"],schema)
            self.assertTrue(body["text"]["format"]["strict"])
            self.assertTrue(any(m.get("role")=="developer" and m.get("content","").startswith("query fixture") for m in body["input"]))
        events=[json.loads(line) for line in result.stdout.splitlines()]
        run=next(e["run_end"]["output"] for e in events if "run_end" in e)
        self.assertEqual(json.loads(run.removeprefix("result: "))["data"],{"n":7})

    def test_registration_and_binding_are_durable_before_child_request(self):
        directory = Path(self.env["NIB_HOME"]) / "sessions"
        prefix = {}
        def child_request():
            # The parent is still blocked inside tools.wait. No Step has
            # committed yet, so a late drain cannot satisfy these assertions.
            prefix.update((p.stem, p.read_bytes()) for p in directory.glob("*.jsonl"))
            return self.billed("child done")

        code = 'const a=await tools.agent({prompt:"held",background:true}); await tools.wait([a.id])'
        self.replies.extend([test_loop.run_call(code), child_request, test_loop.answer("done")])
        result = self.invoke("ask", "--json", "parent")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        sid = json.loads(result.stdout.splitlines()[0])["start"]["session_id"]
        rows = list(map(json.loads, prefix[sid].splitlines()))
        starts = [r for r in rows if "background" in r]
        self.assertEqual([r["background"] for r in starts], [start("a1", "agent")["background"]])
        self.assertEqual(starts[0]["task_ids"]["agent"], 1)
        bindings = [r["agent_session"] for r in rows if "agent_session" in r]
        self.assertEqual([m["id"] for m in bindings], ["a1"])
        self.assertTrue((directory / (bindings[0]["session"] + ".jsonl")).is_file())
        self.assertFalse(any("run_results" in r for r in rows))
        committed = list(map(json.loads, (directory / (sid + ".jsonl")).read_text().splitlines()))
        self.assertEqual([r["background"]["state"] for r in committed if "background" in r],
                         ["started", "finished"])
        self.assertEqual([r["agent_session"] for r in committed if "agent_session" in r], bindings)

        # Reopen exactly the captured prefix in a new isolated home. A lost
        # worker must not restart or consume its ID a second time.
        recovered = self.tmp / "recovered"
        (recovered / "sessions").mkdir(parents=True)
        (recovered / "sessions" / (sid + ".jsonl")).write_bytes(prefix[sid])
        self.env["NIB_HOME"] = str(recovered)
        self.replies.extend([test_loop.run_call(code), self.billed("next"), test_loop.answer("done")])
        resumed = self.invoke("ask", "--json", "--resume", sid, "continue")
        self.assertEqual(resumed.returncode, 0, resumed.stdout + resumed.stderr)
        self.assertEqual(len(self.requests), 6)
        self.assertEqual(json.dumps(self.requests[3][2]["messages"]).count(
            "[background agent a1 lost: process ended]"), 1)
        events = list(map(json.loads, resumed.stdout.splitlines()))
        self.assertEqual([e["background"]["id"] for e in events
                          if e.get("background", {}).get("state") == "started"], ["a2"])

    def test_tool_free_agent_has_actual_child_log_and_inherited_provider_snapshot(self):
        self.env.update(NIB_PROVIDER="chat_completions",NIB_CONTEXT_WINDOW="128000")
        home=Path(self.env["NIB_HOME"]);home.mkdir()
        config=home/"config.toml"
        config.write_text("[limits]\nagent_concurrency=2\n")
        def poisoned_after_parent_resolution():
            config.write_text("this is not valid TOML")
            return test_loop.run_call('await tools.agent({prompt:"child fixture",model:"mock-child",effort:"low"})')
        self.replies.extend([poisoned_after_parent_resolution,self.billed("child answer"),test_loop.answer("done")])
        result=self.invoke("ask","--json","parent-only context")
        self.assertEqual(result.returncode,0,result.stdout+result.stderr)
        child=self.requests[1][2]
        self.assertEqual(self.requests[1][1],self.requests[0][1])
        self.assertEqual(child["model"],"mock-child")
        self.assertEqual(child["reasoning_effort"],"low")
        self.assertFalse(child.get("tools"))
        self.assertNotIn("parent-only context",json.dumps(child))
        events=[json.loads(line) for line in result.stdout.splitlines()]
        run=next(e["run_end"]["output"] for e in events if "run_end" in e)
        value=json.loads(run.removeprefix("result: "))
        self.assertEqual(value["id"],"a1")
        self.assertTrue(value["ok"])
        self.assertEqual(value["text"],"child answer")
        self.assertEqual(value["changes"],[])
        self.assertNotIn("session",value)
        sid=events[0]["start"]["session_id"]
        rows=[json.loads(line) for line in (home/"sessions"/(sid+".jsonl")).read_text().splitlines()]
        mapping=next(row["agent_session"] for row in rows if "agent_session" in row)
        self.assertEqual(mapping["id"],"a1")
        child_rows=[json.loads(line) for line in (home/"sessions"/(mapping["session"]+".jsonl")).read_text().splitlines()]
        self.assertEqual(child_rows[0]["parent_session_id"],sid)
        self.assertTrue(child_rows[0]["tool_free_child"])
        self.assertEqual(child_rows[-1]["messages"][-1]["content"],"child answer")
        self.assertEqual(events[-1]["end"]["usage"]["prompt_tokens"],11)
        self.assertEqual(events[-1]["end"]["timing"]["agent_calls"],1)

    def test_tool_free_fork_uses_owned_snapshot_and_unpaired_tool_placeholder(self):
        self.replies.extend([test_loop.run_call('await tools.agent({prompt:"reason about parent",fork:true})'),
                             self.billed("fork answer"),test_loop.answer("done")])
        result=self.invoke("ask","--json","parent context")
        self.assertEqual(result.returncode,0,result.stdout+result.stderr)
        body=self.requests[1][2]
        self.assertFalse(body.get("tools"))
        self.assertIn("parent context",json.dumps(body))
        self.assertIn("this tool call continues independently",json.dumps(body))
        events=[json.loads(line) for line in result.stdout.splitlines()]
        sid=events[0]["start"]["session_id"]
        home=Path(self.env["NIB_HOME"])/"sessions"
        rows=[json.loads(line) for line in (home/(sid+".jsonl")).read_text().splitlines()]
        mapping=next(row["agent_session"] for row in rows if "agent_session" in row)
        self.assertTrue(mapping["fork"])
        child=json.loads((home/(mapping["session"]+".jsonl")).read_text().splitlines()[0])
        self.assertEqual(child["forked_from"]["session"],sid)
        self.assertEqual(body["prompt_cache_key"],sid)

    def test_fork_second_run_omits_current_real_results(self):
        marker = "FIRST_OUTER_REAL_RESULT"
        (self.cwd / "first.txt").write_text(marker)
        prior = test_loop.run_call("21 * 2")
        prior["choices"][0]["message"]["tool_calls"][0]["id"] = "prior"
        reply = test_loop.run_call('await tools.read({path:"first.txt"})')
        calls = reply["choices"][0]["message"]["tool_calls"]
        fork = test_loop.run_call('await tools.agent({prompt:"second",fork:true})')
        calls.append(dict(fork["choices"][0]["message"]["tool_calls"][0], id="run-2"))
        self.replies.extend([prior, reply, self.billed("child answer"), test_loop.answer("done")])
        result = self.invoke("ask", "--json", "parent")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(len(self.requests), 4)
        child, parent = [r[2]["messages"] for r in self.requests[-2:]]
        self.assertEqual(child[-4]["tool_calls"], parent[-3]["tool_calls"])
        self.assertEqual([m["tool_call_id"] for m in child[-3:-1]], ["run-1", "run-2"])
        self.assertIn("result: 42", child[-5]["content"])
        self.assertIn(marker, parent[-2]["content"])
        self.assertNotIn(marker, json.dumps(child))
        for m in child[-3:-1]:
            self.assertIn("this tool call continues independently", m["content"])
        sid = json.loads(result.stdout.splitlines()[0])["start"]["session_id"]
        directory = Path(self.env["NIB_HOME"]) / "sessions"
        rows = map(json.loads, (directory / (sid + ".jsonl")).read_text().splitlines())
        child_id = next(r["agent_session"]["session"] for r in rows if "agent_session" in r)
        child_log = (directory / (child_id + ".jsonl")).read_text()
        self.assertNotIn(marker, child_log)
        self.assertEqual(child_log.count("this tool call continues independently"), 2)

    def test_tool_free_agent_reuse_preserves_child_identity_and_parent_validation(self):
        code='const a=await tools.agent({prompt:"first child",effort:"low"}); const b=await tools.agent({id:a.id,prompt:"second child"}); [a.id,b.id,b.text]'
        self.replies.extend([test_loop.run_call(code),self.billed("first answer"),self.billed("second answer"),test_loop.answer("done")])
        result=self.invoke("ask","--json","reuse")
        self.assertEqual(result.returncode,0,result.stdout+result.stderr)
        events=[json.loads(line) for line in result.stdout.splitlines()]
        self.assertEqual(next(e["run_end"]["output"] for e in events if "run_end" in e),'result: ["a1","a1","second answer"]')
        first,second=self.requests[1][2],self.requests[2][2]
        self.assertEqual(first["prompt_cache_key"],second["prompt_cache_key"])
        self.assertIn("first answer",json.dumps(second))
        self.assertEqual(second["reasoning_effort"],"low")
        sid=events[0]["start"]["session_id"]
        home=Path(self.env["NIB_HOME"])/"sessions"
        parent=home/(sid+".jsonl")
        rows=[json.loads(line) for line in parent.read_text().splitlines()]
        mappings=[r["agent_session"] for r in rows if "agent_session" in r]
        self.assertEqual(len({m["session"] for m in mappings}),1)
        child=home/(mappings[0]["session"]+".jsonl")
        self.assertEqual(events[-1]["end"]["timing"]["agent_calls"],2)
        self.replies.extend([test_loop.run_call('await tools.agent({id:"a1",prompt:"third child"})'),self.billed("third answer"),test_loop.answer("done")])
        resumed=self.invoke("ask","--json","--resume",sid,"continue")
        self.assertEqual(resumed.returncode,0,resumed.stdout+resumed.stderr)
        self.assertIn("second answer",json.dumps(self.requests[-2][2]))
        child_rows=[json.loads(line) for line in child.read_text().splitlines()]
        self.assertEqual(child_rows[-1]["messages"][-1]["content"],"third answer")
        # A foreign Session cannot reuse the child's id.
        self.replies.extend([test_loop.run_call('await tools.agent({id:"a1",prompt:"foreign"}).then(()=>false,e=>e.message.includes("unknown"))'),test_loop.answer("done")])
        foreign=self.invoke("ask","--json","foreign")
        self.assertEqual(foreign.returncode,0,foreign.stdout+foreign.stderr)
        run=next(e["run_end"]["output"] for line in foreign.stdout.splitlines() if "run_end" in (e:=json.loads(line)))
        self.assertEqual(run,"result: true")

    def test_resume_tool_free_foreground_then_background_after_parent_restart(self):
        code = """
        const a = await tools.agent({prompt:"seed", effort:"low"});
        const b = await tools.agent({resume:a.id, prompt:"continue"});
        [a.id,b.id,b.ok,b.text]
        """
        self.replies.extend([test_loop.run_call(code), self.billed("context one"),
                             self.billed("context two"), test_loop.answer("done")])
        first = self.invoke("ask", "--json", "reuse")
        self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
        events = list(map(json.loads, first.stdout.splitlines()))
        self.assertEqual(next(e["run_end"]["output"] for e in events if "run_end" in e),
                         'result: ["a1","a1",true,"context two"]')
        sid = events[0]["start"]["session_id"]
        code = """
        const b = await tools.agent({resume:"a1",background:true,prompt:"finish"});
        // Until wait claims the result the holder is either active or unclaimed.
        const contenders = await Promise.all([false,true].map(background =>
            tools.agent({resume:b.id,background,prompt:"forbidden"})));
        const r = await tools.wait([b.id]);
        [b.id,b.background,r.results[0].ok,r.results[0].output,
         contenders.every(c=>c.id===b.id && c.ok===false && !!c.error)]
        """
        self.replies.extend([test_loop.run_call(code), self.billed("context three"),
                             test_loop.answer("done")])
        last = self.invoke("ask", "--json", "--resume", sid, "again")
        self.assertEqual(last.returncode, 0, last.stdout + last.stderr)
        events = list(map(json.loads, last.stdout.splitlines()))
        self.assertEqual(next(e["run_end"]["output"] for e in events if "run_end" in e),
                         'result: ["a1",true,true,"context three",true]')
        self.assertEqual(events[-1]["end"]["timing"]["agent_calls"], 1)
        self.assertEqual(events[-1]["end"]["usage"]["prompt_tokens"], 11)
        children = [self.requests[i][2] for i in (1, 2, 5)]
        self.assertEqual(len({c["prompt_cache_key"] for c in children}), 1)
        for child in children:
            self.assertFalse(child.get("tools"))
            self.assertEqual(child["reasoning_effort"], "low")
        self.assertIn("context one", json.dumps(children[1]))
        self.assertIn("context two", json.dumps(children[2]))

    def test_resume_misuse_does_not_start_or_allocate_children(self):
        code = """
        const bad = [null,4,false,[],{}].flatMap(v=>[{resume:v},{id:v}]);
        bad.push({resume:"a1",id:"a1"},{resume:"a1",id:"a2"},
                 {resume:"a1",fork:false},{resume:"a1",fork:true},{id:"a1",fork:false});
        const checks = [];
        for (const background of [false,true]) {
            for (const args of bad)
                checks.push(await tools.agent({prompt:"bad",background,...args})
                    .then(()=>false,e=>!!e.message));
            for (const resume of ["","a1","a999","b1","../a1"]) {
                const r = await tools.agent({prompt:"unknown",background,resume});
                checks.push(r.ok===false && r.id===resume && !!r.error && !r.background);
            }
        }
        const a = await tools.agent({prompt:"valid"});
        [checks.length,checks.every(Boolean),a.id,a.text]
        """
        self.replies.extend([test_loop.run_call(code), self.billed("only child"),
                             test_loop.answer("done")])
        result = self.invoke("ask", "--json", "misuse")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        events = list(map(json.loads, result.stdout.splitlines()))
        self.assertEqual(next(e["run_end"]["output"] for e in events if "run_end" in e),
                         'result: [40,true,"a1","only child"]')
        self.assertEqual(len(self.requests), 3)
        self.assertEqual(self.requests[1][2]["messages"][-1]["content"], "valid")
        self.assertEqual(events[-1]["end"]["timing"]["agent_calls"], 1)

    def test_resume_conflicts_reject_even_for_owned_child(self):
        # A missing id could reject on lookup alone. Use a known, idle child
        # and verify the selector error, then reuse it with both spellings.
        code = """
        const {id} = await tools.agent({prompt:"seed"});
        const errors = [];
        for (const background of [false,true]) {
            for (const args of [{id,resume:id},{id,resume:"a2"},{id,resume:null},
                                {id:null,resume:id},{resume:id,fork:false},
                                {resume:id,fork:true},{id,fork:false},{id,fork:true}]) {
                errors.push(await tools.agent({prompt:"forbidden",background,...args})
                    .then(()=>"resolved",e=>e.message));
            }
        }
        const a = await tools.agent({resume:id,prompt:"via resume"});
        const b = await tools.agent({id:a.id,prompt:"via id"});
        [errors,id,a.id,b.id,b.text]
        """
        self.replies.extend([test_loop.run_call(code), self.billed("seed reply"),
                             self.billed("resume reply"), self.billed("id reply"),
                             test_loop.answer("done")])
        result = self.invoke("ask", "--json", "owned conflicts")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        events = list(map(json.loads, result.stdout.splitlines()))
        output = next(e["run_end"]["output"] for e in events if "run_end" in e)
        errors, *values = json.loads(output.removeprefix("result: "))
        self.assertEqual(errors, (["agent: id and resume cannot be passed together"] * 4 +
                                  ["agent: fork and resume cannot be passed together"] * 4) * 2)
        self.assertEqual(values, ["a1", "a1", "a1", "id reply"])
        children = [body for _, _, body in self.requests[1:-1]]
        self.assertEqual([c["messages"][-1]["content"] for c in children],
                         ["seed", "via resume", "via id"])
        self.assertFalse(any(c.get("tools") for c in children))
        self.assertIn("resume reply", json.dumps(children[-1]["messages"]))
        self.assertEqual(events[-1]["end"]["timing"]["agent_calls"], 3)

    def test_resume_checks_mapped_child_before_job_or_log_repair(self):
        self.replies.extend([test_loop.run_call('await tools.agent({prompt:"seed"})'),
                             self.billed("seed reply"), test_loop.answer("done")])
        seed = self.invoke("ask", "--json", "seed")
        self.assertEqual(seed.returncode, 0, seed.stdout + seed.stderr)
        sid = json.loads(seed.stdout.splitlines()[0])["start"]["session_id"]
        home = Path(self.env["NIB_HOME"]) / "sessions"
        parent = home / (sid + ".jsonl")
        rows = list(map(json.loads, parent.read_text().splitlines()))
        mapping = next(r["agent_session"] for r in rows if "agent_session" in r)
        child = home / (mapping["session"] + ".jsonl")
        original = list(map(json.loads, child.read_text().splitlines()))
        code = """
        const a = await tools.agent({resume:"a1",background:true,prompt:"forbidden"});
        const b = await tools.agent({id:"a1",prompt:"forbidden"}).then(()=>false,()=>true);
        [a.ok,a.id,b]
        """
        for patch in ({"parent_session_id":"foreign"}, {"tool_free_child":False}, {"agent_id":"a2"}):
            with self.subTest(patch=patch):
                torn = records({**original[0], **patch}, *original[1:]) + "{"
                child.write_text(torn)
                before = parent.stat().st_size
                count = len(self.requests)
                self.replies.extend([test_loop.run_call(code), test_loop.answer("done")])
                result = self.invoke("ask", "--json", "--resume", sid, "check")
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                events = list(map(json.loads, result.stdout.splitlines()))
                self.assertEqual(next(e["run_end"]["output"] for e in events if "run_end" in e),
                                 'result: [false,"a1",true]')
                self.assertEqual(len(self.requests), count + 2)
                self.assertEqual(child.read_text(), torn)
                added = list(map(json.loads, parent.read_bytes()[before:].splitlines()))
                self.assertFalse(any("background" in r or "agent_session" in r for r in added))

    def test_background_tool_free_agent_wait_delivers_actual_result_and_usage_once(self):
        code='const a=await tools.agent({prompt:"background reasoning",background:true}); const r=await tools.wait([a.id]); [a.id,r.results[0].output,r.results[0].ok]'
        self.replies.extend([test_loop.run_call(code),self.billed("child completed"),test_loop.answer("done")])
        result=self.invoke("ask","--json","background child")
        self.assertEqual(result.returncode,0,result.stdout+result.stderr)
        events=[json.loads(line) for line in result.stdout.splitlines()]
        self.assertEqual(next(e["run_end"]["output"] for e in events if "run_end" in e),'result: ["a1","child completed",true]')
        self.assertEqual(events[-1]["end"]["usage"]["prompt_tokens"],11)
        self.assertEqual(events[-1]["end"]["timing"]["agent_calls"],1)
        sid=events[0]["start"]["session_id"]
        rows=[json.loads(line) for line in (Path(self.env["NIB_HOME"])/"sessions"/(sid+".jsonl")).read_text().splitlines()]
        self.assertEqual([d["via"] for row in rows for d in row.get("deliveries",[]) if d["event"]["id"]=="a1"],["wait"])

    def test_custom_provider_stored_key_snapshot_is_not_reread_by_child(self):
        home=Path(self.env["NIB_HOME"]);home.mkdir()
        config=home/"config.toml";auth=home/"auth.json"
        url=self.env["NIB_BASE_URL"]
        config.write_text(f'provider="local"\n[providers.local]\nprotocol="chat_completions"\nbase_url="{url}"\nmodel="local-model"\ncontext_window=32768\napi_key_env="LOCAL_API_KEY"\n')
        auth.write_text(json.dumps({"keys":{"local":"synthetic-stored-key"}}))
        self.env.pop("NIB_API_KEY",None)
        self.env.pop("NIB_MODEL",None)
        self.env["NIB_PROVIDER"]="local"
        def changed():
            config.write_text("invalid configuration after resolution")
            auth.write_text(json.dumps({"keys":{"local":"different-synthetic-key"}}))
            return test_loop.run_call('await tools.agent({prompt:"stored credential fixture"})')
        self.replies.extend([changed,self.billed("child answer"),test_loop.answer("done")])
        result=self.invoke("ask","--json","parent")
        self.assertEqual(result.returncode,0,result.stdout+result.stderr)
        self.assertTrue(all(auth=="Bearer synthetic-stored-key" for _,auth,_ in self.requests))
        self.assertEqual(self.requests[1][2]["model"],"local-model")
        self.assertNotIn("synthetic-stored-key",result.stdout+result.stderr)

    def test_codex_fork_child_uses_independent_websocket_transport(self):
        mock,cwd,env=protocols.Protocols.setup_mock(self,"codex","normal",True,"websocket","gpt-6.1-terra")
        mock.step_codes=['const a=await tools.agent({prompt:"child",fork:true,background:true}); await tools.wait([a.id])']
        mock.query_replies=["child answer"]
        result=subprocess.run([str(test_loop.BIN),"ask","--json","parent context"],cwd=cwd,env=env,capture_output=True,text=True,timeout=25)
        self.assertEqual(result.returncode,0,result.stdout+result.stderr)
        self.assertFalse(mock.errors,mock.errors)
        self.assertEqual(len(mock.handshakes),2)
        self.assertEqual(len(mock.frames),3)
        child=mock.frames[1]
        self.assertFalse(child.get("tools"))
        self.assertNotIn("previous_response_id",child)
        self.assertEqual(child["prompt_cache_key"],mock.frames[0]["prompt_cache_key"])
        self.assertIn("this tool call continues independently",json.dumps(child))

    @unittest.skipUnless(sys.platform=="linux","Native configured root hook")
    def test_tool_free_child_has_no_host_hooks_and_root_turn_hook_runs_once(self):
        self.env.update(NIB_PROVIDER="chat_completions",NIB_CONTEXT_WINDOW="128000")
        home=Path(self.env["NIB_HOME"]);home.mkdir()
        (home/"config.toml").write_text('[hooks]\nafter_edit=["echo edit >> edits"]\nturn_end=["echo root >> turns"]\n')
        self.replies.extend([test_loop.run_call('await tools.agent({prompt:"child fixture"})'),
                             self.billed("child"),test_loop.answer("done")])
        result=self.invoke("ask","--json","root")
        self.assertEqual(result.returncode,0,result.stdout+result.stderr)
        self.assertEqual((self.cwd/"turns").read_text(),"root\n")
        self.assertFalse((self.cwd/"edits").exists())

    def test_tool_free_child_never_executes_a_child_tool_call(self):
        child_attempt=test_loop.run_call('await tools.write({path:"should-not-exist",content:"not authorized"})')
        self.replies.extend([test_loop.run_call('await tools.agent({prompt:"child fixture"})'),
                             child_attempt,test_loop.answer("done")])
        result=self.invoke("ask","--json","child safety")
        self.assertEqual(result.returncode,0,result.stdout+result.stderr)
        run=next(e["run_end"]["output"] for line in result.stdout.splitlines() if "run_end" in (e:=json.loads(line)))
        value=json.loads(run.removeprefix("result: "))
        self.assertFalse(value["ok"])
        self.assertIn("child tool execution",value["error"])
        self.assertFalse((self.cwd/"should-not-exist").exists())
        self.assertEqual(len(self.requests),3)

    def test_query_and_tool_free_agent_concurrency_with_real_loopback_workers(self):
        import threading,time
        for name in ("llm","agent"):
            with self.subTest(name=name):
                active=peak=0
                lock=threading.Lock()
                def reply():
                    nonlocal active,peak
                    with lock:
                        active+=1
                        peak=max(peak,active)
                    time.sleep(.12)
                    with lock:active-=1
                    return self.billed("answer")
                self.replies.extend([test_loop.run_call(f'await Promise.all(Array.from({{length:8}},(_,i)=>tools.{name}({{prompt:"fixture "+i}}))); 8'),
                                     *[reply for _ in range(8)],test_loop.answer("done")])
                result=self.invoke("ask","--json","parallel")
                self.assertEqual(result.returncode,0,result.stdout+result.stderr)
                self.assertGreaterEqual(peak,2)
                self.assertLessEqual(peak,4)
                events=[json.loads(line) for line in result.stdout.splitlines()]
                self.assertEqual(events[-1]["end"]["usage"]["prompt_tokens"],88)
                self.assertEqual(events[-1]["end"]["timing"][name+"_calls"],8)


class ToolFreeIdle(streaming.StreamIdleTests,unittest.TestCase):
    def test_tool_free_query_and_child_retry_partial_without_rereading_timeout(self):
        for name in ("llm","agent"):
            with self.subTest(name=name):
                count=0
                def serve(handler,body,attempt):
                    nonlocal count
                    handler.begin()
                    if body.get("tools"):
                        if any(m["role"]=="tool" for m in body["messages"]):
                            handler.chunk(streaming.delta(content="done"))
                            handler.finish_stream(tokens={"prompt_tokens":0,"completion_tokens":0})
                        else:
                            # Parent already resolved timeout and credentials.
                            # Changing synthetic configuration must not affect the child.
                            home=Path(self.env["NIB_HOME"]);home.mkdir(exist_ok=True)
                            (home/"config.toml").write_text("invalid TOML after parent resolution")
                            code=f'await tools.{name}({{prompt:"query fixture"}})'
                            handler.chunk(streaming.delta(tool_calls=[{"index":0,"id":"q","type":"function","function":{"name":"run","arguments":json.dumps({"code":code})}}]))
                            handler.finish_stream("tool_calls",{"prompt_tokens":0,"completion_tokens":0})
                    else:
                        count+=1
                        if count==1:
                            handler.chunk(streaming.delta(content="discarded partial"))
                            handler.pause(1.3)
                        else:
                            handler.chunk(streaming.delta(content="complete"))
                            handler.finish_stream(tokens={"prompt_tokens":11,"completion_tokens":3})
                # Each invocation uses a fresh isolated worktree Session.
                home=Path(self.env["NIB_HOME"])
                if (home/"config.toml").exists():(home/"config.toml").unlink()
                self.new_mock(serve)
                events=self.ask("query idle",timeout=20)
                self.assertEqual(count,2)
                self.assertNotIn("discarded partial",json.dumps(events))
                self.assertEqual(events[-1]["end"]["usage"]["prompt_tokens"],11)
                run=next(e["run_end"]["output"] for e in events if "run_end" in e)
                self.assertIn('"text":"complete"',run)

    def test_stopping_tool_free_child_cancels_its_actual_request_and_records_failed_result(self):
        def serve(handler,body,attempt):
            handler.begin()
            if body.get("tools"):
                if any(m["role"]=="tool" for m in body["messages"]):
                    handler.chunk(streaming.delta(content="done"))
                    handler.finish_stream(tokens={"prompt_tokens":0,"completion_tokens":0})
                else:
                    code='const a=await tools.agent({prompt:"slow child",background:true}); await tools.sleep(300); const stop=await tools.stop({id:a.id,reason:"cancel fixture"}); const again=await tools.stop({id:a.id,reason:"repeat"}); const r=await tools.wait([a.id]); ({stop,again,ok:r.results[0].ok})'
                    handler.chunk(streaming.delta(tool_calls=[{"index":0,"id":"q","type":"function","function":{"name":"run","arguments":json.dumps({"code":code})}}]))
                    handler.finish_stream("tool_calls",{"prompt_tokens":0,"completion_tokens":0})
            else:
                handler.chunk(streaming.delta(content="unfinished child"))
                handler.pause(5)
        self.new_mock(serve)
        self.env["NIB_RECORD"]="on"
        events=self.ask("cancel child",timeout=10)
        value=json.loads(next(e["run_end"]["output"] for e in events if "run_end" in e).removeprefix("result: "))
        notice="Task canceled; unfinished validation has no passing result. Restarting repeats its work."
        stopped={"id":"a1","stopped":True,"reason":"cancel fixture"}
        repeated={"id":"a1","stopped":False,"reason":"repeat"}
        self.assertEqual(value["stop"],{**stopped,"notice":notice})
        self.assertEqual(value["again"],repeated)
        self.assertFalse(value["ok"])
        self.assertEqual([e["notice"] for e in events if "notice" in e],[notice])
        path=Path(self.env["NIB_HOME"])/"sessions"/(events[0]["start"]["session_id"]+".jsonl")
        rows=[json.loads(line) for line in path.read_text().splitlines()]
        self.assertEqual([r["task_stop"] for r in rows if "task_stop" in r],[stopped,repeated])
        self.assertFalse(any("unfinished child" in json.dumps(e) for e in events))
        self.assertEqual([e["background"]["ok"] for e in events if e.get("background",{}).get("state")=="finished"],[False])
        self.assertLess(self.elapsed,5)

        # Exercise the actual committed sidecar, not a hand-written replay fixture.
        calls=[json.loads(line) for line in path.with_suffix(".calls.jsonl").read_text().splitlines()]
        step=next(r for r in rows if r.get("run_results"))
        self.assertEqual(calls[-1]["meta"]["rust_recording_id"],step["run_results"][0]["rust_recording_id"])
        self.assertEqual([c["name"] for c in calls[:-1]],["agent","sleep","stop","stop","wait"])
        self.assertEqual([json.loads(c["result"]) for c in calls[2:4]],[value["stop"],repeated])
        self.assertEqual(json.loads(calls[4]["result"])["results"][0]["ok"],False)
        self.close_mock()
        replay=subprocess.run([str(streaming.BIN),"replay",path.stem,"--all","--json"],
                              cwd=self.cwd,env=self.env,capture_output=True,text=True,timeout=5)
        self.assertEqual(replay.returncode,0,replay.stderr)
        report=json.loads(replay.stdout)
        self.assertEqual((report["total"],report["matched"]),(1,1),report)


@unittest.skipUnless(sys.platform=="linux","Native isolated approved local jobs")
class SessionJobs(unittest.TestCase):
    setUp=test_loop.LoopTest.setUp
    tearDown=test_loop.LoopTest.tearDown
    invoke=test_loop.LoopTest.invoke

    def ask(self,replies,*,ok=True,tune=None):
        self.env["NIB_SANDBOX"]="workspace"
        if tune:self.env["NIB_TUNE"]=tune
        self.replies.extend(replies)
        result=self.invoke("ask","--json","job fixture")
        self.assertEqual(result.returncode==0,ok,result.stdout+result.stderr)
        events=[json.loads(line) for line in result.stdout.splitlines()]
        sid=events[0]["start"]["session_id"]
        path=Path(self.env["NIB_HOME"])/"sessions"/(sid+".jsonl")
        rows=[json.loads(line) for line in path.read_text().splitlines()]
        return events,rows

    def test_real_approved_background_wait_receipt_and_idempotent_consumption(self):
        code="""const task=await tools.bash({command:"printf '%s' hello",background:true});
const waited=await tools.wait([task.id]);
const again=await tools.wait([task.id]);
({task,waited,again})"""
        events,rows=self.ask([test_loop.run_call(code),test_loop.answer("done")])
        output=next(e["run_end"]["output"] for e in events if "run_end" in e)
        value=json.loads(output.removeprefix("result: "))
        self.assertEqual(value["task"]["id"],"b1")
        self.assertEqual(value["waited"]["results"][0]["output"],"hello")
        self.assertTrue(value["waited"]["results"][0]["ok"])
        self.assertEqual(value["again"]["not_pending"],["b1"])
        states=[e["background"]["state"] for e in events if "background" in e]
        self.assertEqual(states,["started","finished"])
        step=next(row for row in rows if row.get("run_results"))
        self.assertEqual(step["task_ids"]["bash"],1)
        self.assertEqual(len(step["deliveries"]),1)
        self.assertEqual(step["deliveries"][0]["via"],"wait")
        self.assertEqual(step["output_bytes"],len(output.encode()))

    def test_real_owned_stop_is_not_success_and_is_idempotent(self):
        code="""const task=await tools.bash({command:"sleep 5",background:true});
const stop=await tools.stop({id:task.id,reason:"fixture cancellation"});
const again=await tools.stop({id:task.id,reason:"repeat"});
const result=await tools.wait([task.id]);
({stop,again,result})"""
        events,rows=self.ask([test_loop.run_call(code),test_loop.answer("done")])
        value=json.loads(next(e["run_end"]["output"] for e in events if "run_end" in e).removeprefix("result: "))
        self.assertTrue(value["stop"]["stopped"])
        self.assertFalse(value["again"]["stopped"])
        self.assertFalse(value["result"]["results"][0]["ok"])
        self.assertEqual([e["background"]["ok"] for e in events if e.get("background",{}).get("state")=="finished"],[False])
        self.assertEqual(len([r for r in rows if "task_stop" in r]),2)

    def test_actual_background_approved_process_cannot_read_outside_workspace(self):
        outside=self.tmp/"private-fixture";outside.write_text("synthetic-private-value")
        code=f'const t=await tools.bash({{command:{json.dumps("cat "+str(outside))},background:true}}); const r=await tools.wait([t.id]); [r.results[0].ok,r.results[0].output.includes("synthetic-private-value")]'
        events,_=self.ask([test_loop.run_call(code),test_loop.answer("done")])
        self.assertEqual(next(e["run_end"]["output"] for e in events if "run_end" in e),"result: [false,false]")
        self.assertNotIn("synthetic-private-value",json.dumps([e for e in events if "run_start" not in e]))

    def test_user_and_tool_delivery_own_output_and_utf8_carry(self):
        for tune,via in ((None,"insert"),("delivery=tool","fold")):
            with self.subTest(via=via):
                self.requests.clear()
                code='const t=await tools.bash({command:"printf %s 你好",background:true}); await tools.sleep(120); t.id'
                events,rows=self.ask([test_loop.run_call(code),test_loop.answer("done")],tune=tune)
                steps=[r for r in rows if "model_ms" in r]
                receipt=next(d for row in rows for d in row.get("deliveries",[]) if d["event"]["id"]=="b1")
                self.assertEqual(receipt["via"],via)
                own=next(e["run_end"]["output"] for e in events if "run_end" in e)
                self.assertEqual(steps[0]["output_bytes"],len(own.encode()))
                self.assertEqual(steps[1]["output_bytes"],receipt["output_bytes"])
                history=self.requests[-1][2]["messages"]
                if via=="insert":
                    self.assertEqual(history[-1]["role"],"user")
                    self.assertIn("你好",history[-1]["content"])
                    self.assertNotIn("source",history[-1])
                else:
                    self.assertEqual(history[-1]["role"],"tool")
                    self.assertIn("你好",history[-1]["content"])
                    self.assertEqual(steps[0]["run_results"][0]["output"],own)

    def test_final_reply_waits_for_owned_local_job_without_showing_provisional_text(self):
        events,rows=self.ask([test_loop.run_call('const t=await tools.bash({command:"sleep 0.7",background:true});t.id'),
                              test_loop.answer("provisional"),test_loop.answer("verified")])
        self.assertEqual(events[-1]["end"]["text"],"verified")
        self.assertEqual(len(self.requests),3)
        self.assertFalse(any(e.get("delta",{}).get("text")=="provisional" for e in events))
        self.assertEqual(sum(e.get("notice")=="Waiting." for e in events),1)
        self.assertTrue(any(m.get("waiting")==True for row in rows for m in row.get("messages",[])))

    def test_step_limit_settles_owned_job_without_an_extra_model_request(self):
        self.env["NIB_MAX_STEPS"]="1"
        events,rows=self.ask([test_loop.run_call('const t=await tools.bash({command:"sleep 0.1",background:true});t.id')],ok=False)
        self.assertEqual(len(self.requests),1)
        self.assertTrue(any(e.get("background",{}).get("state")=="finished" for e in events))
        self.assertTrue(any(d["event"]["id"]=="b1" for r in rows for d in r.get("deliveries",[])))
        self.assertIn("Step limit",events[-1]["error"]["message"])


if __name__ == "__main__":
    unittest.main()
