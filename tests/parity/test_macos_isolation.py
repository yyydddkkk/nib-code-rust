"""Native macOS workspace commands; mock provider, disposable state only."""
import json
from pathlib import Path
import subprocess
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import test_loop


@unittest.skipUnless(sys.platform == "darwin", "native macOS Seatbelt")
class MacIsolation(unittest.TestCase):
    tearDown = test_loop.LoopTest.tearDown
    invoke = test_loop.LoopTest.invoke

    def setUp(self):
        test_loop.LoopTest.setUp(self)
        self.env = {k: self.env[k] for k in (
            "HOME", "NIB_HOME", "NIB_BASE_URL", "NIB_MODEL", "NIB_API_KEY", "NO_PROXY"
        )}
        self.env.update(PATH="/usr/bin:/bin", TMPDIR=str(self.tmp),
                        NIB_PROVIDER="chat_completions", NIB_CONTEXT_WINDOW="128000",
                        CODEX_HOME=str(self.tmp / "codex"))
        self.state = Path(self.env["NIB_HOME"])
        self.state.mkdir()
        self.config = self.state / "config.toml"
        self.config.write_text('[sandbox]\nmode = "workspace"\n')

    def ask(self, code, *, deny_backend=False, expect_hook=False):
        self.replies.extend([test_loop.run_call(code), test_loop.answer("done")])
        args = ["ask", "--json", "isolated fixture"]
        if deny_backend:
            # Disable the backend only in the temporary test process. Never
            # move a system executable or rely on PATH to select the backend.
            result = subprocess.run([
                "/usr/bin/sandbox-exec", "-p",
                '(version 1)(allow default)(deny process-exec (literal "/usr/bin/sandbox-exec"))',
                str(test_loop.BIN), *args
            ], cwd=self.cwd, env=self.env, capture_output=True, text=True, timeout=30)
        else:
            result = self.invoke(*args)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        events = [json.loads(line) for line in result.stdout.splitlines()]
        run = next(e["run_end"] for e in events if "run_end" in e)
        self.assertTrue(run["ok"], run)
        lines = run["output"].split("result: ", 1)[1].splitlines()
        self.assertEqual(len(lines), 2 if expect_hook else 1, lines)
        if expect_hook:
            self.assertEqual(json.loads(lines[1]), {"hook": {
                "command": "touch marker", "exit_code": 1, "output": "Isolated hook unavailable"
            }})
        return json.loads(lines[0])

    def test_off_and_unavailable_are_closed(self):
        self.config.write_text('[sandbox]\nmode = "off"\n')
        self.assertEqual(self.ask("[typeof tools.bash]"), ["undefined"])
        self.config.write_text('[sandbox]\nmode = "workspace"\n')
        self.assertEqual(self.ask("[typeof tools.bash]", deny_backend=True), ["undefined"])

    def test_workspace_grants_cwd_symlinks_and_denials(self):
        extra = self.tmp / 'explicit "quoted" \\ root'
        extra.mkdir()
        outside = self.tmp / "outside"
        outside.write_text("private fixture")
        (self.cwd / "link").symlink_to(outside)
        (self.cwd / "sub").mkdir()
        self.config.write_text('[sandbox]\nmode = "workspace"\nwritable = '
                               + json.dumps([str(extra)]) + "\n")
        code = """
        const extra = EXTRA;
        const outside = OUTSIDE;
        await tools.write({path:"sub/data",content:"local"});
        await tools.write({path:extra+"/data",content:"granted"});
        const local=await tools.bash({command:"cat data",cwd:"sub"});
        const granted=await tools.bash({command:"cat data",cwd:extra});
        const escaped=await tools.bash({command:"cat link"});
        const external=await tools.bash({command:"cat ../outside"});
        const blocked=await tools.write({path:outside,content:"bad"}).then(()=>false,()=>true);
        const cwd=await tools.bash({command:"pwd",cwd:".."}).then(()=>false,()=>true);
        [local,granted,escaped,external,blocked,cwd]
        """.replace("EXTRA", json.dumps(str(extra))).replace("OUTSIDE", json.dumps(str(outside)))
        local, granted, escaped, external, blocked, cwd = self.ask(code)
        self.assertEqual(local, {"exit_code": 0, "output": "local"})
        self.assertEqual(granted, {"exit_code": 0, "output": "granted"})
        for result in (escaped, external):
            self.assertNotEqual(result["exit_code"], 0)
            self.assertIn("Operation not permitted", result["output"])
            self.assertNotIn("private fixture", result["output"])
        self.assertTrue(blocked and cwd)
        self.assertEqual(outside.read_text(), "private fixture")
        self.assertEqual((extra / "data").read_text(), "granted")

    def test_nested_private_state_and_hooks_remain_closed(self):
        private = self.cwd / "private"
        private.mkdir()
        self.env["CODEX_HOME"] = str(private)
        (private / "auth.json").write_text('{"fixture":"synthetic-private-value"}')
        self.config.write_text('[sandbox]\nmode = "workspace"\n[hooks]\n'
                               'after_edit = ["touch marker"]\n')
        value = self.ask("""
        await tools.write({path:"ordinary",content:"fixture"});
        const result=await tools.bash({command:"cat private/auth.json"});
        const rejected=[];
        for (const command of ["sh -c true","/bin/cat ordinary","git status","make","python3 -m unittest"])
            rejected.push(await tools.bash({command}).then(()=>false,()=>true));
        [result,rejected]
        """, expect_hook=True)
        self.assertNotEqual(value[0]["exit_code"], 0)
        self.assertNotIn("synthetic-private-value", value[0]["output"])
        self.assertEqual(value[1], [True] * 5)
        self.assertFalse((self.cwd / "marker").exists())

    def test_owned_lifecycle(self):
        value = self.ask("""
        const literal=await tools.bash({command:"printf '%s' 'hello; touch marker'"});
        const failed=await tools.bash({command:"false"});
        const timed=await tools.bash({command:"sleep 5",timeout_ms:80});
        const task=await tools.bash({command:"sleep 10",background:true});
        await tools.sleep(150);
        const stop=await tools.stop({id:task.id,reason:"test cancellation"});
        const again=await tools.stop({id:task.id,reason:"repeat"});
        const waited=await tools.wait([task.id]);
        [literal,failed,timed,stop.stopped,again.stopped,waited.results[0].ok]
        """)
        self.assertEqual(value[0], {"exit_code": 0, "output": "hello; touch marker"})
        self.assertEqual(value[1]["exit_code"], 1)
        self.assertIsNone(value[2]["exit_code"])
        self.assertTrue(value[2]["timed_out"])
        self.assertLess(value[2]["elapsed_ms"], 3000)
        self.assertEqual(value[3:], [True, False, False])
        self.assertFalse((self.cwd / "marker").exists())


if __name__ == "__main__":
    unittest.main()
