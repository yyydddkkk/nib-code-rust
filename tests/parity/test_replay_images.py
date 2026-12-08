"""Offline replay of pinned JSONL shapes, with no live provider or host tool."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

BIN = Path(os.environ.get("NIB_TEST_BIN", Path(__file__).resolve().parents[2] / "target/debug/nib")).resolve()
ID = "0123456789abcdef" * 2


def assistant(code, ident="r"):
    return {"role": "assistant", "tool_calls": [{"id": ident, "function": {"name": "run", "arguments": json.dumps({"code": code})}}]}


def tool(output, ident="r"):
    return {"role": "tool", "tool_call_id": ident, "content": output}


def call(index, seq, name, args, result=None, step=1, run=0, **extra):
    return dict(step=step, run=run, index=index, seq=seq, name=name, args=args,
                ok=True, result=json.dumps(result, ensure_ascii=False), **extra)


def meta(step=1, run=0, **extra):
    return {"step": step, "run": run, "meta": {"start_ms_epoch": 1700000000123, "end": "ok", **extra}}


class Replay(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(("NIB_", "OPENAI_", "ANTHROPIC_", "CODEX_", "DEEPSEEK_", "XAI_"))}
        self.env.update(HOME=str(self.root), NIB_HOME=str(self.root / "nib"), CODEX_HOME=str(self.root / "codex"), NIB_RECORD="off")
        self.sessions = self.root / "nib/sessions"
        self.sessions.mkdir(parents=True)
        (self.root / "codex").mkdir()
        self.main = self.sessions / (ID + ".jsonl")
        self.calls = self.sessions / (ID + ".calls.jsonl")

    def write(self, main, calls):
        for path, rows in [(self.main, main), (self.calls, calls)]:
            path.write_text("".join(json.dumps(row) + "\n" for row in rows))

    def fixture(self, code, expected, calls):
        self.write([{"messages": [{"role": "system", "content": "synthetic"}]},
                    {"from": 1, "messages": [assistant(code), tool(expected)]}], calls)

    def command(self, *args, ok=True):
        result = subprocess.run([str(BIN), "replay", ID, *args], cwd=self.root, env=self.env,
                                text=True, capture_output=True, timeout=10)
        self.assertEqual(result.returncode == 0, ok, result.stdout + result.stderr)
        return result

    def replay(self, *args):
        before = {p: p.read_bytes() for p in self.sessions.iterdir()}
        report = json.loads(self.command(*args, "--json").stdout)
        self.assertEqual(before, {p: p.read_bytes() for p in self.sessions.iterdir()})
        return report

    def test_race_and_global_indices_without_effects(self):
        code = 'const a=tools.read({path:"sample",limit:1}).then(()=>console.log("first")); const b=tools.write({path:"never-created",content:"fixture"}).then(()=>console.log("second")); await Promise.all([a,b]); console.log("done");'
        calls = [call(1,0,"write",{"path":"never-created","content":"fixture"},{}),
                 call(0,1,"read",{"limit":1,"path":"sample"},{"text":"a"}), meta(), meta(3), meta(4)]
        self.write([{"messages":[{"role":"system","content":"s"}]},
                    {"from":1,"messages":[assistant(code),tool("second\nfirst\ndone")]},
                    {"from":3,"messages":[{"role":"assistant","content":"final"}]},
                    {"from":4,"messages":[assistant("42"),tool("result: 42")]},
                    {"from":1,"messages":[{"role":"user","content":"summary"}]}], calls)
        report = self.replay("--all")
        self.assertEqual((report["total"],report["matched"],report["undetermined"]),(3,2,1),report)
        self.assertEqual([r["run"] for r in report["reports"]],["1:0","3:0","4:0"])
        self.assertFalse((self.root / "never-created").exists())
        self.assertEqual(self.replay("--run","1:0")["output"],"second\nfirst\ndone")

    def test_script_lookup_and_unrecorded_rejection(self):
        row = call(0,0,"read",{"path":"sample"},{"text":"alpha"})
        self.fixture('console.log((await tools.read({path:"sample"})).text);',"alpha",[row,meta()])
        script = self.root / "diagnose.js"
        script.write_text('console.log((await tools.read({path:"sample"})).text); console.log((await tools.read({path:"sample"})).text); try { await tools.read({path:"missing"}); } catch(e) { console.log(e.message); }')
        report = self.replay("--run","1:0","--script",str(script))
        self.assertIsNone(report["match"])
        self.assertEqual(report["output"],"alpha\nalpha\nnot recorded: read")
        self.assertFalse(report["incomplete"])

    def test_first_argument_divergence(self):
        self.fixture('await tools.read({path:"actual"});',"not relevant",
                     [call(0,0,"read",{"path":"expected"},{}),meta()])
        report = self.replay("--run","1:0")
        self.assertIs(report["match"],False)
        self.assertFalse(report["incomplete"])
        self.assertIn('index 0: expected name=read args={"path":"expected"}',report["divergence"])
        self.assertIn('actual name=read args={"path":"actual"}',report["divergence"])

    def test_date_now_is_fixed_and_flagged(self):
        self.fixture('console.log(Date.now(), new Date().getTime(), Date.now());',"1700000000123 1700000000123 1700000000123",[meta()])
        report=self.replay("--run","1:0")
        self.assertTrue(report["match"],report)
        self.assertTrue(report["uses_time"])
        self.assertFalse(report["uses_random"])

    def test_zero_call_runs_and_output_differences(self):
        self.fixture("42","wrong",[meta()])
        report=self.replay("--all")
        self.assertEqual(report["divergences"],1)
        self.assertEqual(report["differences"],[{"run":"1:0","divergence":"output differs"}])
        self.assertIn("replay 1:0: diff:",self.command("--all").stdout)

    def test_missing_meta_and_explicit_termination(self):
        code='console.log(await tools.sleep(5));'
        for rows,end in [([call(0,0,"sleep",5,None)],None),
                         ([call(0,0,"sleep",5,None),meta(end="timeout")],"timeout"),
                         ([call(0,0,"sleep",5,None),meta(end="cancelled")],"cancelled")]:
            self.fixture(code,"null",rows)
            report=self.replay("--run","1:0")
            self.assertTrue(report["incomplete"])
            self.assertIsNone(report["match"])
            self.assertEqual(report["end"],end)

    def test_aliases_and_truncation(self):
        row=call(0,0,"read",{},{"text":"你😀\t\x00"})
        digest=hashlib.sha256(row["result"].encode()).hexdigest()
        row["sha256"]=digest
        alias=call(1,1,"read",{},None,sha256=digest)
        alias["result"]={"same_as":digest}
        self.fixture('const a=await tools.read(); const b=await tools.read(); console.log(a.text===b.text);',"true",[row,alias,meta()])
        self.assertTrue(self.replay("--run","1:0")["match"])
        row["truncated"]=True
        self.fixture('await tools.read(); await tools.read();',"unused",[row,alias,meta()])
        report=self.replay("--run","1:0")
        self.assertTrue(report["incomplete"])
        self.assertIsNone(report["match"])

    def test_output_policy_legacy_private_comparison(self):
        token="ghp_"+"a"*36
        self.fixture("console.log("+json.dumps(token)+");",token,[meta()])
        report=self.replay("--run","1:0")
        self.assertTrue(report["match"])
        self.assertEqual(report["output"],"[REDACTED]")
        self.assertNotIn(token,json.dumps(report))

    def test_ordinary_errors_drain_pending_calls(self):
        code = 'tools.read({}).then(v=>console.log(v.text)); throw new Error("fixture");'
        expected = "settled\nError: fixture\n[Run script failed. Correct the script and continue the task; this error is not a reason to end the Turn.]"
        self.fixture(code,expected,[call(0,0,"read",{},{"text":"settled"}),meta(end="error")])
        report=self.replay("--run","1:0")
        self.assertTrue(report["match"],report)
        self.assertFalse(report["incomplete"])

    def test_fewer_calls_and_missing_alias(self):
        self.fixture("42","result: 42",[call(0,0,"read",{},{}),meta()])
        report=self.replay("--run","1:0")
        self.assertFalse(report["match"],report)
        self.assertIn("actual no call",report["divergence"])
        row=call(0,0,"read",{},None)
        row["result"]={"same_as":"missing"}
        self.fixture("await tools.read();","result: \"\"",[row,meta()])
        report=self.replay("--run","1:0")
        self.assertTrue(report["incomplete"])
        self.assertIsNone(report["match"])

    def test_invalid_arguments(self):
        for args in [(),("--run","0:0"),("--all","--run","1:0"),("--run","1:-1"),("--all","--json","--json"),("--all","--script","x")]:
            self.command(*args,ok=False)


if __name__ == "__main__":
    unittest.main()
