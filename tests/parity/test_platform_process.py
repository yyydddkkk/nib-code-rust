"""Offline platform boundary checks against the worktree nib binary.

Native fixture lifecycle and cwd checks live in src/platform/process.rs.
The CLI tests establish configuration validation and the lack of model dispatch,
not integrated hook execution or OS sandbox parity.
"""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

BIN = Path(os.environ.get("NIB_TEST_BIN", Path(__file__).resolve().parents[2] / "target/debug/nib")).resolve()
sys.path.insert(0,str(Path(__file__).resolve().parents[1]))
import test_loop
import test_provider_protocols as protocols


class PlatformBoundary(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="nib-platform-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.cwd = self.root / "workspace"
        self.nib = self.root / "nib"
        self.codex = self.root / "codex"
        for path in (self.cwd, self.nib, self.codex):
            path.mkdir()
        self.config = self.nib / "config.toml"
        self.env = {k: os.environ[k] for k in ("PATH", "SYSTEMROOT", "TMPDIR") if k in os.environ}
        self.env.update(HOME=str(self.root), USERPROFILE=str(self.root),
                        NIB_HOME=str(self.nib), CODEX_HOME=str(self.codex),
                        NIB_BASE_URL="http://127.0.0.1:1/v1", NIB_MODEL="mock",
                        NIB_PROVIDER="chat_completions", NIB_API_KEY="synthetic-provider-key",
                        CUSTOM_TOKEN="synthetic-custom-key")

    def invoke(self, *args):
        return subprocess.run([str(BIN), *args], cwd=self.cwd, env=self.env,
                              capture_output=True, text=True, timeout=10)

    def test_default_and_configured_hooks_are_inert_in_standalone_run(self):
        for config in ("", '[hooks]\nafter_edit = ["touch should-not-run"]\n'
                           'turn_end = ["touch should-not-run"]\n'):
            with self.subTest(config=config):
                self.config.write_text(config)
                result = self.invoke("config", "show")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(json.loads(result.stdout)["model"], "mock")
                result = self.invoke("js", "42")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(json.loads(result.stdout)["value"], "42")
                self.assertFalse((self.cwd / "should-not-run").exists())

    def test_invalid_hook_configuration_does_not_echo_secrets(self):
        for value in ('after_edit = "synthetic-hook-secret"',
                      'turn_end = [1]',
                      'turn_end = ["synthetic-hook-secret\\nsecond"]',
                      'after_edit = [""]',
                      'synthetic-hook-secret = []'):
            with self.subTest(value=value):
                self.config.write_text("[hooks]\n" + value)
                result = self.invoke("config", "show")
                self.assertNotEqual(result.returncode, 0)
                self.assertTrue(any(message in result.stderr for message in ("Invalid hooks configuration","must be an array of strings","unknown hooks key")),result.stderr)
                self.assertNotIn("synthetic-hook-secret", result.stdout + result.stderr)
                self.assertNotIn("synthetic-provider-key", result.stdout + result.stderr)
                self.assertNotIn("synthetic-custom-key", result.stdout + result.stderr)

    def test_config_show_does_not_disclose_hook_commands(self):
        self.config.write_text('[hooks]\nafter_edit = ["synthetic-hook-secret"]\n'
                               'turn_end = ["notify"]\n')
        result = self.invoke("config", "show")
        self.assertEqual(result.returncode, 0, result.stderr)
        for secret in ("synthetic-hook-secret", "synthetic-provider-key", "synthetic-custom-key"):
            self.assertNotIn(secret, result.stdout + result.stderr)

    def test_model_code_has_no_process_or_hook_capability(self):
        self.config.write_text('[hooks]\nafter_edit = ["touch should-not-run"]\n')
        result = self.invoke("js", "[typeof tools.bash, typeof tools.spawn, "
                             "typeof tools.hook, typeof process, typeof require]")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(json.loads(result.stdout)["value"]), ["undefined"] * 5)
        self.assertFalse((self.cwd / "should-not-run").exists())


@unittest.skipUnless(sys.platform=="linux","Native Linux isolated hook runner")
class HookIntegration(unittest.TestCase):
    setUp=test_loop.LoopTest.setUp
    tearDown=test_loop.LoopTest.tearDown
    invoke=test_loop.LoopTest.invoke

    def configure(self, after=(), end=(), sandbox=""):
        self.env.update(NIB_CONTEXT_WINDOW="128000",NIB_PROVIDER="chat_completions")
        home=Path(self.env["NIB_HOME"])
        home.mkdir(exist_ok=True)
        (home/"config.toml").write_text("[hooks]\nafter_edit = "+json.dumps(after,ensure_ascii=False)+
            "\nturn_end = "+json.dumps(end,ensure_ascii=False)+"\n"+sandbox)

    def ask(self,code,ok=True,record=False):
        if record:self.env["NIB_RECORD"]="on"
        self.replies.extend([test_loop.run_call(code),test_loop.answer("done")])
        result=self.invoke("ask","--json","hook fixture")
        self.assertEqual(result.returncode==0,ok,result.stdout+result.stderr)
        events=[json.loads(line) for line in result.stdout.splitlines()]
        sid=events[0]["start"]["session_id"]
        rows=[json.loads(line) for line in (Path(self.env["NIB_HOME"])/"sessions"/(sid+".jsonl")).read_text().splitlines()]
        return sid,events,rows

    def test_batch_and_silent_success_with_quoted_paths(self):
        self.configure(["printf '%s\\n' \"$NIB_EVENT\" \"$NIB_FILES\" > files; printf '%s\\n' {files} > args; echo once >> count"])
        _,events,rows=self.ask('await tools.write({path:"a b",content:"hello"}); await tools.write({path:"c\'你好",content:"hello"});')
        self.assertEqual((self.cwd/"count").read_text(),"once\n")
        self.assertEqual((self.cwd/"args").read_text(),"a b\nc'你好\n")
        self.assertEqual((self.cwd/"files").read_text(),"after_edit\na b\nc'你好\n")
        end=next(e["run_end"] for e in events if "run_end" in e)
        self.assertTrue(end["ok"])
        self.assertNotIn('"hook"',end["output"])
        hooks=[r["hook"] for r in rows if "hook" in r]
        self.assertEqual(len(hooks),1)
        self.assertEqual(hooks[0]["event"],"after_edit")
        self.assertEqual(hooks[0]["exit_code"],0)

    def test_failure_payload_and_ordered_stop_without_replaying_hook(self):
        self.configure(["echo failed; exit 1","touch should-not-run"])
        sid,events,rows=self.ask('await tools.write({path:"fixture",content:"ok"}); 7',record=True)
        output=next(e["run_end"]["output"] for e in events if "run_end" in e)
        self.assertIn('{"hook":{"command":"echo failed; exit 1","exit_code":1,"output":"failed\\n"}}',output)
        self.assertTrue(next(e["run_end"]["ok"] for e in events if "run_end" in e))
        self.assertTrue(any("hook echo failed; exit 1 · exit 1" in e.get("notice","") for e in events))
        self.assertFalse((self.cwd/"should-not-run").exists())
        self.assertEqual([r["hook"]["exit_code"] for r in rows if "hook" in r],[1])
        # Replay must use the recorded hook payload without executing the hook.
        replay=self.invoke("replay",sid,"--all","--json")
        self.assertEqual(replay.returncode,0,replay.stderr)
        self.assertEqual(json.loads(replay.stdout)["matched"],1)

    def test_turn_end_status_and_ambient_credentials_are_not_inherited(self):
        self.env["CUSTOM_TOKEN"]="synthetic-custom"
        self.configure(end=["printf '%s:%s' \"$NIB_EVENT\" \"$NIB_TURN_STATUS\" > ended; printf '%s:%s' \"${NIB_API_KEY-unset}\" \"${CUSTOM_TOKEN-unset}\" > environment"])
        # The template above is user configuration, not model input.
        _,events,rows=self.ask("42")
        self.assertEqual((self.cwd/"ended").read_text(),"turn_end:completed")
        self.assertEqual((self.cwd/"environment").read_text(),"unset:unset")
        self.assertEqual([r["hook"]["event"] for r in rows if "hook" in r],["turn_end"])
        self.env["NIB_MAX_STEPS"]="1"
        self.replies.append(test_loop.run_call("1"))
        failed=self.invoke("ask","--json","failed")
        self.assertNotEqual(failed.returncode,0)
        self.assertEqual((self.cwd/"ended").read_text(),"turn_end:failed")

    def test_configured_hook_has_no_ambient_loopback_network(self):
        # Only the already-running isolated test provider is used as a
        # defensive network boundary probe; no external endpoint is contacted.
        code=f'import socket; s=socket.socket(); s.settimeout(0.2); open("net-result","w").write(str(s.connect_ex(("127.0.0.1",{self.server.server_port})))); s.close()'
        import shlex
        self.configure(end=["python3 -c "+shlex.quote(code)])
        _,events,rows=self.ask("42")
        self.assertNotEqual((self.cwd/"net-result").read_text(),"0")
        self.assertEqual([r["hook"]["exit_code"] for r in rows if "hook" in r],[0])

    def test_external_write_is_denied_by_native_isolation(self):
        external=self.tmp/"outside"
        external.write_text("unchanged")
        self.configure([f"printf denied > '{external}'"])
        _,events,rows=self.ask('await tools.write({path:"fixture",content:"ok"})')
        self.assertEqual(external.read_text(),"unchanged")
        self.assertIn('"hook"',next(e["run_end"]["output"] for e in events if "run_end" in e))
        self.assertNotEqual(next(r["hook"]["exit_code"] for r in rows if "hook" in r),0)

    def test_same_size_process_modification_invalidates_file_observation(self):
        target=self.cwd/"target";target.write_text("old")
        self.configure(["printf new > target"])
        def reply(i,code):
            row=test_loop.run_call(code)
            row["choices"][0]["message"]["tool_calls"][0]["id"]=f"r{i}"
            return row
        self.replies.extend([
            reply(0,'await tools.read({path:"target"})'),
            reply(1,'await tools.write({path:"trigger",content:"created"})'),
            reply(2,'await tools.write({path:"target",content:"bad"}).then(()=>false,e=>e.message.includes("changed since"))'),
            test_loop.answer("done")])
        result=self.invoke("ask","--json","same size check")
        self.assertEqual(result.returncode,0,result.stderr)
        self.assertEqual(target.read_text(),"new")
        runs=[e["run_end"] for line in result.stdout.splitlines() if "run_end" in (e:=json.loads(line))]
        self.assertEqual(runs[-1]["output"],"result: true")

    def test_explicit_generated_roots_do_not_widen_cwd_or_protected_stores(self):
        extra=self.tmp/"extra";extra.mkdir()
        other=self.tmp/"other";other.mkdir()
        self.configure(sandbox='[sandbox]\nmode = "workspace"\nwritable = '+json.dumps([str(extra)])+"\n")
        code=f"""const a=await tools.write({{path:{json.dumps(str(extra/'allowed'))},content:"ok"}}).then(()=>true,()=>false);
const b=await tools.write({{path:{json.dumps(str(other/'denied'))},content:"no"}}).then(()=>false,()=>true);
[a,b]"""
        _,events,_=self.ask(code)
        self.assertEqual(next(e["run_end"]["output"] for e in events if "run_end" in e),"result: [true,true]")
        self.assertEqual((extra/"allowed").read_text(),"ok")
        self.assertFalse((other/"denied").exists())

    def test_private_temporary_space_and_explicit_cache_roots(self):
        cache=self.tmp/"cache";cache.mkdir()
        inherited=self.tmp/"bin";inherited.mkdir()
        self.configure([f'printf fixture > "$TMPDIR/fixture"; printf ok > /dev/null; printf cached > "{cache/"hook-cache"}"'],
                       sandbox='[sandbox]\nmode = "workspace"\nwritable = '+json.dumps([str(cache)])+"\n")
        code=f"""await tools.write({{path:"trigger",content:"ok"}});
const allowed=await tools.write({{path:{json.dumps(str(cache/"file-cache"))},content:"ok"}}).then(()=>true,()=>false);
const denied=await tools.write({{path:{json.dumps(str(inherited/"not-allowed"))},content:"no"}}).then(()=>false,()=>true);
[allowed,denied]"""
        _,events,rows=self.ask(code)
        self.assertEqual(next(e["run_end"]["output"] for e in events if "run_end" in e),"result: [true,true]")
        self.assertEqual((cache/"hook-cache").read_text(),"cached")
        self.assertEqual((cache/"file-cache").read_text(),"ok")
        self.assertFalse((inherited/"not-allowed").exists())
        self.assertTrue(all(r["hook"]["exit_code"]==0 for r in rows if "hook" in r))
        # Native temp writes stayed inside the disposable namespace.
        self.assertFalse((self.tmp/"fixture").exists())

    def test_symlink_outside_cannot_be_written_by_file_or_configured_hook(self):
        outside=self.tmp/"outside.txt";outside.write_text("before")
        (self.cwd/"alias").symlink_to(outside)
        self.configure(["printf after > alias"],sandbox='[sandbox]\nmode = "workspace"\n')
        code='const denied=await tools.write({path:"alias",content:"after"}).then(()=>false,()=>true); await tools.write({path:"trigger",content:"ok"}); denied'
        _,events,_=self.ask(code)
        output=next(e["run_end"]["output"] for e in events if "run_end" in e)
        self.assertTrue(output.startswith("result: true"),output)
        self.assertIn('"hook"',output)
        self.assertEqual(outside.read_text(),"before")

    def test_unconfigured_hooks_do_not_execute_on_actual_file_changes(self):
        self.configure()
        _,events,rows=self.ask('await tools.write({path:"fixture",content:"ok"})')
        self.assertTrue(next(e["run_end"]["ok"] for e in events if "run_end" in e))
        self.assertFalse(any("hook" in row for row in rows))

    def test_scoped_cwd_uses_only_explicit_roots_for_files_and_local_process(self):
        extra=self.tmp/"extra";extra.mkdir()
        other=self.tmp/"other";other.mkdir()
        (extra/"value.txt").write_text("extra")
        self.configure(sandbox='[sandbox]\nmode = "workspace"\nwritable = '+json.dumps([str(extra)])+"\n")
        reply=test_loop.run_call("")
        code="""const p=await tools.read({path:"value.txt"});
const g=await tools.glob({pattern:"*.txt"});
const dir=await tools.bash({command:"pwd"});
({text:p.text,paths:g.paths,cwd:dir.output.trim()})"""
        reply["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]=json.dumps({"code":code,"cwd":str(extra)})
        self.replies.extend([reply,test_loop.answer("done")])
        result=self.invoke("ask","--json","scoped")
        self.assertEqual(result.returncode,0,result.stderr)
        end=next(e["run_end"] for line in result.stdout.splitlines() if "run_end" in (e:=json.loads(line)))
        self.assertEqual(json.loads(end["output"].removeprefix("result: ")),{"text":"extra","paths":["value.txt"],"cwd":str(extra)})
        reply=test_loop.run_call("42")
        reply["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]=json.dumps({"code":"42","cwd":str(other)})
        self.replies.extend([reply,test_loop.answer("done")])
        result=self.invoke("ask","--json","outside cwd")
        self.assertEqual(result.returncode,0,result.stderr)
        events=[json.loads(line) for line in result.stdout.splitlines()]
        self.assertFalse(any("run_start" in e for e in events))
        self.assertIn("outside authorized workspace",next(e["run_end"]["output"] for e in events if "run_end" in e))

    def test_ordinary_local_build_uses_no_external_dependencies(self):
        self.configure(sandbox='[sandbox]\nmode = "workspace"\n')
        (self.cwd/"fixture.c").write_text("int add(int a, int b) { return a+b; }\n")
        _,events,_=self.ask('const r=await tools.bash({command:"cc -c fixture.c -o fixture.o",timeout_ms:30000}); r.exit_code')
        run=next(e["run_end"] for e in events if "run_end" in e)
        self.assertTrue(run["ok"],run)
        self.assertEqual(run["output"],"result: 0",run)
        self.assertTrue((self.cwd/"fixture.o").is_file())

    @unittest.skipUnless(os.environ.get("NIB_TEST_LOCAL_RUST_TOOLCHAIN"),"Explicit installed compiler fixture")
    def test_ordinary_rust_build_with_explicit_readonly_toolchain(self):
        self.configure(sandbox='[sandbox]\nmode = "workspace"\n')
        self.env["NIB_LOCAL_RUST_TOOLCHAIN"]=os.environ["NIB_TEST_LOCAL_RUST_TOOLCHAIN"]
        (self.cwd/"src").mkdir()
        (self.cwd/"src/main.rs").write_text('fn main() { println!("fixture"); }\n')
        (self.cwd/"Cargo.toml").write_text('[package]\nname="fixture"\nversion="0.1.0"\nedition="2024"\n')
        _,events,_=self.ask('const r=await tools.bash({command:"cargo check --offline",timeout_ms:30000}); r.exit_code')
        run=next(e["run_end"] for e in events if "run_end" in e)
        self.assertTrue(run["ok"],run)
        self.assertEqual(run["output"],"result: 0",run)

    def test_codex_synthetic_store_remains_inaccessible_to_files_and_local_process(self):
        mock,root,env=protocols.Protocols.setup_mock(self,"codex","normal",False,"sse","gpt-6.1-terra")
        root=Path(root)
        workspace=root/"project";workspace.mkdir()
        codex=root/"codex";codex.mkdir()
        nib=root/"nib";nib.mkdir()
        auth=codex/"auth.json"
        (root/"auth.json").rename(auth)
        env.update(NIB_HOME=str(nib),CODEX_HOME=str(codex))
        env["NIB_SANDBOX"]="workspace"
        code=f"""const denied=await tools.read({{path:{json.dumps(str(auth))}}}).then(()=>false,()=>true);
const proc=await tools.bash({{command:{json.dumps("cat "+str(auth))}}});
[denied,proc.exit_code!==0]"""
        mock.step_codes=[code]
        result=subprocess.run([str(BIN),"ask","--json","check fixture"],cwd=workspace,env=env,capture_output=True,text=True,timeout=15)
        self.assertEqual(result.returncode,0,result.stdout+result.stderr)
        self.assertFalse(mock.errors,mock.errors)
        output=next(e["run_end"]["output"] for line in result.stdout.splitlines() if "run_end" in (e:=json.loads(line)))
        self.assertTrue(output.endswith("result: [true,true]"),output)
        self.assertNotIn(protocols.KEY,result.stdout+result.stderr)
        self.assertNotIn("synthetic-refresh", result.stdout+result.stderr)

    def test_approved_direct_developer_commands_and_dangerous_operation_denial(self):
        self.configure(sandbox='[sandbox]\nmode = "workspace"\n')
        (self.cwd/"sub").mkdir()
        (self.cwd/"fixture").write_text("preserved")
        code="""const a=await tools.bash({command:"printf '%s' 'hello world'"});
const b=await tools.bash({command:"pwd",cwd:"sub"});
const c=await tools.bash({command:"false"});
const d=await tools.bash({command:"sleep 5",timeout_ms:50});
const denied=await tools.bash({command:"rm fixture"}).then(()=>false,e=>e.message.includes("refused by nib"));
({a,b,c,d,denied})"""
        sid,events,rows=self.ask(code,record=True)
        run=next(e["run_end"] for e in events if "run_end" in e)
        self.assertTrue(run["ok"],run)
        self.assertTrue(run["output"].startswith("Bash: 4 commands completed; bash #2 exit 1, bash #3 timed out."))
        value=json.loads(run["output"].split("result: ",1)[1])
        self.assertEqual(value["a"],{"exit_code":0,"output":"hello world"})
        self.assertEqual(value["b"]["output"].strip(),str(self.cwd/"sub"))
        self.assertEqual(value["c"]["exit_code"],1)
        self.assertTrue(value["d"]["timed_out"])
        self.assertIsNone(value["d"]["exit_code"])
        self.assertTrue(value["denied"])
        self.assertEqual((self.cwd/"fixture").read_text(),"preserved")
        self.assertEqual(run["tool_summary"]["counts"],[{"name":"bash","count":5}])
        self.assertEqual(run["tool_summary"]["failures"],1)
        self.assertEqual(run["tool_summary"]["operations"][2]["exit_code"],1)
        self.assertIn("approved direct local developer commands",rows[0]["messages"][0]["content"])
        replay=self.invoke("replay",sid,"--all","--json")
        self.assertEqual(replay.returncode,0,replay.stderr)
        self.assertEqual(json.loads(replay.stdout)["matched"],1)

    def test_local_process_completion_summary_uses_creation_order(self):
        self.configure(sandbox='[sandbox]\nmode = "workspace"\n')
        _,events,_=self.ask('await Promise.all(Array.from({length:6},()=>tools.bash({command:"false"}))); 7')
        output=next(e["run_end"]["output"] for e in events if "run_end" in e)
        self.assertEqual(output,"Bash: 6 commands completed; bash #0 exit 1, bash #1 exit 1, bash #2 exit 1, bash #3 exit 1, 2 more.\nresult: 7")

    def test_legacy_off_mode_does_not_grant_unrestricted_process_or_file_access(self):
        self.configure(sandbox='[sandbox]\nmode = "off"\n')
        outside=self.tmp/"outside.txt";outside.write_text("unchanged")
        code=f'const denied=await tools.write({{path:{json.dumps(str(outside))},content:"no"}}).then(()=>false,()=>true); [typeof tools.bash,denied]'
        _,events,rows=self.ask(code)
        self.assertEqual(next(e["run_end"]["output"] for e in events if "run_end" in e),'result: ["undefined",true]')
        self.assertEqual(outside.read_text(),"unchanged")
        self.assertIn("Local process execution is disabled",rows[0]["messages"][0]["content"])
        extra=self.tmp/"explicit";extra.mkdir()
        self.configure(sandbox='[sandbox]\nmode = "workspace"\nwritable = '+json.dumps([str(extra)])+"\n")
        self.env["NIB_SANDBOX"]="off"
        _,events,_=self.ask(f'const denied=await tools.write({{path:{json.dumps(str(extra/"file"))},content:"no"}}).then(()=>false,()=>true); [typeof tools.bash,denied]')
        self.assertEqual(next(e["run_end"]["output"] for e in events if "run_end" in e),'result: ["undefined",true]')
        self.assertFalse((extra/"file").exists())

    @unittest.skipUnless(os.name=="posix","POSIX cancellation")
    def test_cancelled_turn_runs_configured_status_hook_once(self):
        import signal
        self.configure(end=['printf "%s" "$NIB_TURN_STATUS" > ended'])
        self.replies.append(test_loop.run_call("await tools.sleep(10000)"))
        process=subprocess.Popen([str(BIN),"ask","--json","cancel fixture"],cwd=self.cwd,env=self.env,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
        try:
            for line in process.stdout:
                if "run_start" in json.loads(line):break
            else:self.fail("Run did not start")
            process.send_signal(signal.SIGINT)
            out,err=process.communicate(timeout=10)
            self.assertNotEqual(process.returncode,0,out+err)
            self.assertEqual((self.cwd/"ended").read_text(),"cancelled")
            path=next((Path(self.env["NIB_HOME"])/"sessions").glob("*.jsonl"))
            hooks=[r["hook"] for line in path.read_text().splitlines() if "hook" in (r:=json.loads(line))]
            self.assertEqual([r["event"] for r in hooks],["turn_end"])
        finally:
            if process.poll() is None:process.kill();process.communicate()


if __name__ == "__main__":
    unittest.main()
