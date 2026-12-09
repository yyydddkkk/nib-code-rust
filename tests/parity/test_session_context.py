"""Session prompt and context tests using the current Chat Completions mock."""
import hashlib
import json
import os
import signal
from pathlib import Path
import subprocess
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import test_loop
from test_loop import answer, run_call
import test_provider_protocols as protocols
import test_provider_summary as summaries
import test_provider_streaming as streaming


class SessionContextTest(unittest.TestCase):
    setUp = test_loop.LoopTest.setUp
    tearDown = test_loop.LoopTest.tearDown
    invoke = test_loop.LoopTest.invoke

    def ask(self, *args, ok=True):
        result = self.invoke("ask", "--json", *args)
        self.assertEqual(result.returncode == 0, ok, result.stdout+result.stderr)
        self.assertEqual(result.stderr, "")
        events = [json.loads(line) for line in result.stdout.splitlines()]
        self.assertIn("end" if ok else "error", events[-1])
        return events

    def log(self, events):
        path = Path(self.env["NIB_HOME"]) / "sessions" / (events[0]["start"]["session_id"]+".jsonl")
        return [row for line in path.read_text().splitlines() if "source" not in (row := json.loads(line))]

    def test_instructions_profiles_and_frozen_resume(self):
        home = Path(self.env["NIB_HOME"])
        home.mkdir()
        (home / "AGENTS.md").write_text("GLOBAL_MARKER")
        ignored=home/"xdg"/"nib";ignored.mkdir(parents=True)
        (ignored/"AGENTS.md").write_text("LEGACY_XDG_NOT_USED")
        self.env["XDG_CONFIG_HOME"]=str(ignored.parent)
        (self.cwd / ".git").write_text("gitdir: /unused")
        (self.cwd / "AGENTS.md").write_text("PROJECT_MARKER")
        self.cwd = self.cwd / "sub"
        self.cwd.mkdir()
        (self.cwd / "AGENTS.md").write_text("NOT_ROOT")
        self.env.update(NIB_MODEL="proxy/DeepSeek-flash", NIB_TUNE="validation=existing-only")
        self.replies.append(answer("first"))
        events = self.ask("one")
        header = self.log(events)[0]
        system = header["messages"][0]["content"]
        self.assertLess(system.index("GLOBAL_MARKER"), system.index("PROJECT_MARKER"))
        self.assertNotIn("NOT_ROOT", system)
        self.assertNotIn("LEGACY_XDG_NOT_USED",system)
        base = system.split("\n\nInstructions below apply in order; later instructions take priority.\n")[0]
        self.assertEqual(header["system_sha"], hashlib.sha256(base.encode()).hexdigest()[:12])
        self.assertEqual((header["family"], header["profile"]), ("deepseek", "deepseek"))
        self.assertEqual(header["tuning"], dict(delivery="tool", validation="existing-only", continuation="generic"))
        (home / "AGENTS.md").write_text("CHANGED")
        self.env["NIB_TUNE"] = "invalid"
        self.replies.append(answer("second"))
        resumed = self.ask("-c", "two")
        self.assertEqual(self.log(resumed)[0], header)
        self.assertEqual(self.requests[-1][2]["messages"][0]["content"], system)
        self.ask("invalid tuning", ok=False)
        self.assertEqual(len(self.requests), 2)

    def test_turn_budget_changes_are_exposed_without_rewriting_system(self):
        self.env["NIB_MAX_STEPS"]="5"
        self.replies.append(answer("first")); first=self.ask("one")
        header=self.log(first)[0]
        for cap in ("5","7",None):
            if cap is None:self.env.pop("NIB_MAX_STEPS",None)
            else:self.env["NIB_MAX_STEPS"]=cap
            self.replies.append(answer("next")); events=self.ask("-c","prompt")
            self.assertEqual(self.log(events)[0],header)
            wire=self.requests[-1][2]["messages"][-1]["content"]
            if cap=="5":self.assertEqual(wire,"prompt")
            elif cap=="7":self.assertEqual(wire,"[Current Turn budget; configuration changed since the system prompt was recorded]\nThis Turn may use at most 7 Steps; when they run out, the Turn stops without another model request.\n\nprompt")
            else:self.assertEqual(wire,"[Current Turn budget: no Step limit; configuration changed since the system prompt was recorded]\n\nprompt")

    def test_patch_labels_prompt_hash_budget_and_frozen_resume(self):
        self.env["NIB_RUN_OUTPUT_BYTES"]="16384"
        self.replies.append(answer("before")); first=self.ask("first")
        header=self.log(first)[0]
        system=header["messages"][0]["content"]
        self.assertNotIn("patches_off",header)
        self.assertIn("share 16 KiB per Run",system)
        self.assertIn("JSON-escaped double-quoted strings",system)
        self.env["NIB_PATCHES_OFF"]="unknown,json-escape,expected-continuation,json-escape,no-shell-search"
        self.replies.append(answer("resume")); resumed=self.ask("--resume",first[0]["start"]["session_id"],"second")
        self.assertEqual(self.log(resumed)[0],header)
        self.replies.append(answer("fresh")); fresh=self.ask("new Session")
        other=self.log(fresh)[0]
        self.assertEqual(other["patches_off"],["expected-continuation","json-escape","no-shell-search"])
        self.assertNotEqual(other["system_sha"],header["system_sha"])
        self.assertNotIn("JSON-escaped double-quoted strings",other["messages"][0]["content"])

    def test_prompt_footprint_uses_actual_offline_wire_fixtures(self):
        script=Path(__file__).resolve().parents[2]/"scripts/prompt_footprint.py"
        output=subprocess.check_output([sys.executable,str(script),"--fixtures","--binary",str(protocols.BIN)],env=self.env,text=True,timeout=20)
        rows=[json.loads(line) for line in output.splitlines()]
        self.assertEqual(len(rows),6)
        self.assertNotIn("tools",rows[0])
        self.assertEqual([r["profile"] for r in rows[1:]],["codex","claude","deepseek","default","default"])
        self.assertTrue(all("Working directory: /work" in r["system"] for r in rows))
        for row in rows[1:]:self.assertTrue(row["tools"]);self.assertNotIn("effort",json.dumps(row["tools"]))
        self.assertNotIn("synthetic",output)

    def test_model_families(self):
        for model, family, profile in [
            ("openai/GPT-6", "gpt", "codex"),
            ("codex", "gpt", "codex"),
            ("anthropic/claude-sonnet", "claude", "claude"),
            ("google/gemini-3", "gemini", "default"),
            ("proxy/unknown", "unknown", "default"),
            ("GPT-6.1-Terra","gpt","codex"),
            ("proxy/codex-mini","gpt","codex"),
            ("my-gpt-wrapper","unknown","default"),
            ("deepseek","unknown","default"),
            ("qwen3-coder","unknown","default"),
        ]:
            self.env["NIB_MODEL"] = model
            self.replies.append(answer("done"))
            header = self.log(self.ask("profile"))[0]
            self.assertEqual(self.requests[-1][2]["model"],model)
            self.assertEqual((header["family"], header["profile"]), (family, profile))
            self.assertEqual(header["tuning"], dict(delivery="user", validation="single", continuation="generic"))

    def test_explicit_step_cap_countdown(self):
        self.env["NIB_MAX_STEPS"] = "2"
        self.replies.extend([run_call("1"), run_call("2")])
        # Distinct call IDs within the same Turn.
        self.replies[1]["choices"][0]["message"]["tool_calls"][0]["id"] = "run-2"
        events = self.ask("loop", ok=False)
        self.assertEqual(events[-1]["error"]["steps"], 2)
        self.assertIn("stopped after 2 steps", events[-1]["error"]["message"])
        self.assertEqual(len(self.requests), 2)
        header, *steps = self.log(events)
        self.assertIn("at most 2 Steps", header["messages"][0]["content"])
        for step, left in zip(steps, (1, 0)):
            self.assertEqual(step["run_results"][0]["remaining_steps"], left)
            self.assertTrue(step["messages"][-1]["content"].endswith(f"[{left} Steps left in this Turn]"))
        self.assertEqual(self.requests[1][2]["messages"][-1], test_loop.chat_wire(steps[0]["messages"])[-1])

    def test_compaction_preserves_pending_user_and_replays_replacement(self):
        self.env["NIB_CONTEXT_WINDOW"] = "2000"
        for i in range(3):
            self.replies.append(answer("x"*1400))
            self.ask("prior", *(["-c"] if i else []))
        self.replies.extend([answer("summary"), answer("final")])
        events = self.ask("-c", "pending " + "z"*500)
        self.assertTrue(any("compacted context:" in e.get("notice","") for e in events))
        summarize, continued = [r[2] for r in self.requests[-2:]]
        self.assertNotIn("tools", summarize)
        self.assertEqual(summarize["thinking"], {"type":"disabled"})
        self.assertIn("max_tokens", summarize)
        self.assertEqual(continued["messages"][-1]["content"], "pending " + "z"*500)
        replacement = next(r for r in self.log(events) if r["messages"] and
                           r["messages"][0].get("content","").startswith("Earlier session summary:"))
        self.assertLessEqual(replacement["context_tokens"], 1000)
        self.assertNotIn("usage", replacement)
        self.assertEqual(events[-1]["end"]["steps"], 1)
        self.replies.append(answer("again"))
        self.ask("-c", "next")
        self.assertEqual(self.requests[-1][2]["messages"],
                         continued["messages"] + [{"role":"assistant","content":"final"},{"role":"user","content":"next"}])


class SessionLimits(unittest.TestCase):
    def fixture(self,provider,codes):
        mock,cwd,env=protocols.Protocols.setup_mock(self,"chat" if provider=="chat" else "codex","normal",False,"sse","mock-model" if provider=="chat" else "gpt-6.1-terra")
        if provider=="chat":env["NIB_PROVIDER"]="chat_completions"
        mock.step_codes=codes
        return mock,cwd,env

    def ask(self,mock,cwd,env,*args,ok=True):
        result=subprocess.run([str(protocols.BIN),"ask","--json",*args],cwd=cwd,env=env,capture_output=True,text=True,timeout=30)
        self.assertEqual(result.returncode==0,ok,result.stdout+result.stderr)
        self.assertEqual(result.stderr,"")
        self.assertFalse(mock.errors,mock.errors)
        events=[json.loads(line) for line in result.stdout.splitlines()]
        return events

    def test_default_turn_has_sixty_steps_without_implicit_cap(self):
        for provider in ("chat","codex"):
            with self.subTest(provider=provider):
                mock,cwd,env=self.fixture(provider,["6*7"]*59)
                events=self.ask(mock,cwd,env,"unlimited")
                self.assertEqual(events[-1]["end"]["steps"],60)
                self.assertEqual(len(mock.posts),60)
                runs=[e["run_end"]["output"] for e in events if "run_end" in e]
                self.assertEqual(len(runs),59)
                self.assertTrue(all("Steps left in this Turn]" not in r for r in runs))
                self.assertTrue(all("This Turn may use at most" not in json.dumps(body) for _,_,body in mock.posts))

    def test_five_step_limit_countdown_and_no_sixth_request(self):
        for provider in ("chat","codex"):
            with self.subTest(provider=provider):
                mock,cwd,env=self.fixture(provider,["6*7"]*8);env["NIB_MAX_STEPS"]="5"
                events=self.ask(mock,cwd,env,"limited",ok=False)
                self.assertEqual(events[-1]["error"]["steps"],5)
                self.assertEqual(len(mock.posts),5)
                self.assertIn("stopped after 5 steps",events[-1]["error"]["message"])
                outputs=[e["run_end"]["output"] for e in events if "run_end" in e]
                self.assertNotIn("Steps left in this Turn]",outputs[0])
                for output,left in zip(outputs[1:],(3,2,1,0)):
                    self.assertTrue(output.endswith(f"[{left} Steps left in this Turn]"));self.assertEqual(output.count(f"[{left} Steps left in this Turn]"),1)
                for _,_,body in mock.posts:
                    self.assertIn("This Turn may use at most 5 Steps; when they run out, the Turn stops without another model request.",json.dumps(body))
                sid=events[0]["start"]["session_id"]
                rows=[json.loads(line) for line in (Path(env["NIB_HOME"])/"sessions"/(sid+".jsonl")).read_text().splitlines()]
                stored=[m["content"] for r in rows for m in r.get("messages",[]) if m["role"]=="tool"]
                self.assertNotIn("Steps left in this Turn]",stored[0])
                for value,left in zip(stored[1:],(3,2,1,0)):self.assertTrue(value.endswith(f"[{left} Steps left in this Turn]"))
                for (_,_,body),prior in zip(mock.posts[1:],stored):
                    results=[m.get("output",m.get("content")) for m in body.get("messages",body.get("input",[])) if m.get("role")=="tool" or m.get("type")=="function_call_output"]
                    self.assertEqual(results[-1],prior)

    def test_countdown_is_outside_pure_run_payload_budget(self):
        for provider in ("chat","codex"):
            for budget in (16384,32768):
                with self.subTest(provider=provider,budget=budget):
                    mock,cwd,env=self.fixture(provider,["console.log('x'.repeat(50000))"]*5)
                    env.update(NIB_MAX_STEPS="5",NIB_RUN_OUTPUT_BYTES=str(budget),NIB_RECORD="on")
                    events=self.ask(mock,cwd,env,"large output",ok=False)
                    self.assertEqual(events[-1]["error"]["steps"],5)
                    sid=events[0]["start"]["session_id"]
                    rows=[json.loads(line) for line in (Path(env["NIB_HOME"])/"sessions"/(sid+".jsonl")).read_text().splitlines()]
                    outputs=[m["content"] for row in rows for m in row.get("messages",[]) if m["role"]=="tool"]
                    self.assertEqual(len(outputs),5)
                    for output,left in zip(outputs[1:],(3,2,1,0)):
                        self.assertEqual(output.removesuffix(f"\n[{left} Steps left in this Turn]"),outputs[0])
                        self.assertGreater(len(output.encode()),budget)
                    self.assertIn("bytes omitted",outputs[0])
                    self.assertGreater(len(outputs[0].encode()),budget-1024)
                    self.assertLessEqual(len(outputs[0].encode()),budget)
                    self.assertEqual(outputs,[e["run_end"]["output"] for e in events if "run_end" in e])
                    for (_,_,body),prior in zip(mock.posts[1:],outputs):
                        messages=body.get("messages",body.get("input",[]))
                        results=[m.get("output",m.get("content")) for m in messages if m.get("role")=="tool" or m.get("type")=="function_call_output"]
                        self.assertEqual(results[-1],prior)
                    self.assertIn(f"share {budget//1024} KiB per Run",rows[0]["messages"][0]["content"])
                    replay=subprocess.run([str(protocols.BIN),"replay",sid,"--all","--json"],cwd=cwd,env=env,capture_output=True,text=True,timeout=20)
                    self.assertEqual(replay.returncode,0,replay.stderr)
                    self.assertEqual(json.loads(replay.stdout)["matched"],5)

    def test_effort_constant_across_six_steps(self):
        for provider in ("chat","codex"):
            cases=[(value,False,None) for value in ("high","medium","low","default","off","none","minimal","xhigh","max")]+[("default",True,None)]
            if provider=="codex":cases.append(("off",False,"gpt-6.1-sol"))
            for effort,implicit,model in cases:
                with self.subTest(provider=provider,effort=effort,implicit=implicit,model=model):
                    mock,cwd,env=self.fixture(provider,["1","2","1+2","throw new Error('fixture')","5"])
                    if model:env["NIB_MODEL"]=model
                    if effort=="default" and not implicit:env["NIB_REASONING_EFFORT"]="high"
                    events=self.ask(mock,cwd,env,*([] if implicit else ["--effort",effort]),"constant effort")
                    base=("low" if model else "none") if provider=="codex" and effort=="off" else effort
                    self.assertEqual([e["step"] for e in events if "step" in e],[{"n":n,"effort":base} for n in range(1,7)])
                    runs=[e["run_end"] for e in events if "run_end" in e]
                    self.assertEqual([r["ok"] for r in runs],[True,True,True,False,True])
                    self.assertIn("3",runs[2]["output"])
                    self.assertEqual(len(mock.posts),6)
                    for _,_,body in mock.posts:
                        if provider=="codex":
                            if base=="default":self.assertNotIn("reasoning",body)
                            else:self.assertEqual(body["reasoning"]["effort"],base)
                        else:self.assertEqual(body.get("reasoning_effort"),None if effort in ("default","off") else effort)
                        self.assertNotIn("effort",json.dumps(body["tools"]))
                        self.assertNotIn("@run",json.dumps(body["tools"]))
                        for marker in ("run's effort","effort-specific","step_effort","effort_source"):self.assertNotIn(marker,json.dumps(body))
                    sid=events[0]["start"]["session_id"]
                    rows=[json.loads(line) for line in (Path(env["NIB_HOME"])/"sessions"/(sid+".jsonl")).read_text().splitlines()]
                    self.assertEqual([r["effort"] for r in rows if "model_ms" in r],[base]*6)


@unittest.skipUnless(os.name=="posix","POSIX interruption signals")
class SessionInterrupted(unittest.TestCase):
    provider="chat_completions"
    setUp=streaming.StreamIdleTests.setUp
    close_mock=streaming.StreamIdleTests.close_mock
    new_mock=streaming.StreamIdleTests.new_mock
    command=streaming.StreamIdleTests.command
    ask=streaming.StreamIdleTests.ask
    assert_events=streaming.StreamIdleTests.assert_events
    cancel_on=streaming.ProviderStreamingTests.cancel_on

    def interrupt(self,reasoning,signal_number=signal.SIGINT,resume=None):
        def serve(h,body,attempt):
            h.begin()
            if self.provider=="codex":
                if reasoning is not None:h.chunk(streaming.frame(type="response.reasoning_summary_text.delta",delta=reasoning))
                h.chunk(streaming.frame(type="response.output_text.delta",delta="partial answer"))
            else:
                if reasoning is not None:h.chunk(streaming.delta(reasoning_content=reasoning))
                h.chunk(streaming.delta(content="partial answer"))
            h.pause(30)
        self.new_mock(serve)
        self.env.update(NIB_STREAM_IDLE_TIMEOUT_S="30",NIB_REQUEST_TIMEOUT_S="30")
        args=["--resume",resume] if resume else []
        events=self.cancel_on("interrupt stalled",lambda e:e.get("delta",{}).get("text")=="partial answer",signal_number,*args)
        self.assertEqual(events[-1]["error"]["steps"],0)
        sid=events[0]["start"]["session_id"]
        rows=[json.loads(line) for line in (Path(self.env["NIB_HOME"])/"sessions"/(sid+".jsonl")).read_text().splitlines()]
        return sid,rows[-1]["messages"][-1]

    def test_interrupt_stalled_stream_preserves_visible_text_and_chat_reasoning(self):
        for sig,marker in [(signal.SIGINT,"[interrupted by user]"),(signal.SIGTERM,"[interrupted: process terminated]")]:
            with self.subTest(sig=sig):
                sid,last=self.interrupt("Let me think.",sig)
                self.assertEqual(last["content"],"partial answer\n\n"+marker)
                self.assertEqual(last["reasoning"]["data"],"Let me think.")
                self.new_mock(streaming.timed_stream("normal"))
                events=self.ask("after interrupt","--resume",sid)
                self.assertEqual(events[-1]["end"]["text"],"complete")
                history=self.server.observed()[0]["body"]["messages"]
                self.assertEqual(history[-2]["reasoning_content"],"Let me think.")
                self.assertEqual(history[-2]["content"],last["content"])

    def test_interrupted_reasoning_placeholder_only_when_required(self):
        for model,thinking,reasoning,expected in [("deepseek-flash","on",None,"[interrupted by user]"),("claude-sonnet-5-5","on",None,None),("claude-sonnet-5-5","on","thinking","thinking"),("deepseek-flash","off","ignored",None)]:
            with self.subTest(model=model,thinking=thinking,reasoning=reasoning):
                self.env.update(NIB_MODEL=model,NIB_THINKING=thinking)
                _,last=self.interrupt(reasoning)
                self.assertEqual(last.get("reasoning",{}).get("data"),expected)
        self.env.update(NIB_MODEL="claude-sonnet-5-5",NIB_THINKING="on")
        def seed(h,body,attempt):
            h.begin();h.chunk(streaming.delta(reasoning_content="previous reasoning"));h.chunk(streaming.delta(content="complete"));h.finish_stream()
        self.new_mock(seed);events=self.ask("seed")
        sid=events[0]["start"]["session_id"]
        _,last=self.interrupt(None,resume=sid)
        self.assertEqual(last["reasoning"]["data"],"[interrupted by user]")

    def test_interrupted_non_chat_reasoning_is_not_replayed(self):
        self.provider="codex"
        self.env.update(NIB_PROVIDER="codex",NIB_CODEX_TRANSPORT="sse")
        auth=Path(self.env["CODEX_HOME"]);auth.mkdir()
        (auth/"auth.json").write_text(json.dumps({"tokens":{"access_token":"synthetic-auth","account_id":"synthetic-account"}}))
        _,last=self.interrupt("non-replayable reasoning")
        self.assertNotIn("reasoning",last)
        self.assertNotIn("reasoning_content",last)
        self.assertNotIn("continuation",last)

# Run the existing substantive summary suite as part of this slice's gate.
ProviderSummary=summaries.ProviderSummary


if __name__ == "__main__":
    unittest.main()
