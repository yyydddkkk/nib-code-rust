"""Offline replay of pinned JSONL shapes, with no live provider or host tool."""
import hashlib
import json
import os
from pathlib import Path
import select
import socket
import subprocess
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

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


def finished(step, output, ident="r1", index=0, **fields):
    return {"kind": "run", "state": "finished", "id": ident, "ok": True,
            "completion": {"step": step, "run_index": index, "output": output,
                           "ok": True, "run_ms": 1, "tool_bytes": 0, "calls": [],
                           "calls_omitted": 0, "changes": [], **fields}}


def receipt(event, via="wait"):
    return {"via": via, "event": event, "output_bytes": len(event["completion"]["output"].encode())}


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

    def test_reused_background_id_and_repeated_receipts_across_compaction(self):
        first = finished(1, "first")
        second = finished(2, "summary\nsecond", completion_summary="summary")
        registration = {"tool_call_id": "r", "background_id": "r1", "remaining_steps": 1}
        rows = [
            {"messages": [{"role": "system", "content": "synthetic"},
                          assistant("0"), tool("inherited")],
             "forked_from": {"session": "parent", "message_count": 3}},
            {"from": 3, "messages": [assistant('console.log("first")'), tool("registered")],
             "run_results": [registration]},
            {"background": first},
            {"from": 5, "messages": [assistant('console.log("second")'), tool("registered")],
             "run_results": [registration], "deliveries": [receipt(first), receipt(first)]},
            # A replacement changes history length but neither adds Steps nor delivers.
            {"from": 1, "messages": [assistant("0"), tool("retained")],
             "deliveries": [receipt(finished(1, "replacement")), receipt(second)]},
            {"from": 3, "messages": [{"role": "user", "source": "background",
                                       "background_id": "r1", "background_run": second["completion"]}],
             "deliveries": []},
            {"background": dict(second, state="lost")},
            {"from": 4, "messages": [], "deliveries": [receipt(finished(2, "wrong", "r2"))]},
        ]
        calls = [meta(2), meta(1)]
        self.write(rows, calls)
        with self.main.open("a") as log:
            log.write(json.dumps({"background": second}))  # uncommitted
        pending = self.replay("--all")
        self.assertEqual((pending["total"], pending["matched"], pending["undetermined"]),
                         (2, 1, 1), pending)
        self.assertTrue(self.replay("--run", "2:0")["incomplete"])

        rows.extend([
            {"background": finished(2, "earlier")},
            {"from": 4, "messages": [assistant('console.log("own")'), tool("own\nInbox: second")],
             "run_results": [{"tool_call_id": "r", "output": "own"}],
             "deliveries": [receipt(second, "fold"), receipt(first, "fold")]},
            {"from": 6, "messages": [], "deliveries": [
                receipt(second), receipt(finished(2, "stale", "r2")),
                receipt(finished(3, "not the foreground output"))]},
        ])
        self.write(rows, calls + [meta(3)])
        report = self.replay("--all")
        self.assertEqual((report["total"], report["matched"]), (3, 3), report)
        self.assertEqual([(r["run"], r["output"]) for r in report["reports"]],
                         [("2:0", "summary\nsecond"), ("1:0", "first"), ("3:0", "own")])
        self.assertEqual(self.replay("--run", "2:0"), report["reports"][0])

    def test_recovered_legacy_completion_uses_background_id_and_run_index(self):
        msg = assistant('console.log("own")')
        msg["tool_calls"].extend(assistant('console.log("done")', "other")["tool_calls"])
        rows = [
            {"messages": [{"role": "system", "content": "synthetic"}],
             "tuning": {"delivery": "tool"}},
            {"from": 1, "messages": [msg, tool("own\nInbox"), tool("registered", "other")],
             "run_results": [{"tool_call_id": "r", "output_bytes": 3},
                             {"tool_call_id": "other", "background_id": "r7"}]},
        ]
        self.write(rows, [meta(run=1), meta()])
        legacy = {"role": "user", "source": "background", "background_id": "r7",
                  "background_run": finished(1, "done", "r7", 1)["completion"]}
        with self.main.open("a") as log:
            log.write('{"torn":\n')
            for row in [
                {"repair": True},
                {"from": 4, "messages": [legacy]},
                {"background": {"kind": "run", "id": "r7", "state": "finished"}},
                {"from": 5, "messages": [dict(legacy, id="r7", background_id="r8",
                                               background_run=finished(1, "wrong", index=1)["completion"])]},
            ]:
                log.write(json.dumps(row) + "\n")
        report = self.replay("--all")
        self.assertEqual((report["total"], report["matched"]), (2, 2), report)

    def test_background_recovery_discards_only_uncommitted_utf8_tails(self):
        self.write([{"messages": [assistant('console.log("完成")'), tool("registered")],
                     "run_results": [{"tool_call_id": "r", "background_id": "r1"}]},
                    {"background": finished(1, "完成")}], [meta()])
        for path in (self.main, self.calls):
            with path.open("ab") as log:
                log.write('{"partial":"完'.encode()[:-1])
        self.assertTrue(self.replay("--run", "1:0")["match"])
        with self.calls.open("ab") as log:
            log.write(b'"}\n')
        self.command("--all", ok=False)

    def test_native_background_interleaving_and_interrupted_footer(self):
        # Reuse both public IDs; only the Step, Run index and native identity
        # together identify the completion and recording.
        code = 'await tools.write({path:"proof",content:"never"}); console.log("done")'
        rows = [{"from": 2 * i, "messages": [assistant(code), tool("registered")],
                 "run_results": [{"tool_call_id": "r", "background_id": "r1",
                                  "rust_recording_id": str(i + 1), "remaining_steps": 1}]}
                for i in range(5)]
        rows.extend({"background": finished(i, "done")} for i in (5, 4, 3, 1))
        for invalid in (dict(finished(2, "done"), kind="bash"),
                        dict(finished(2, "done"), id=None),
                        dict(finished(2, "done"), state="lost"),
                        finished(2, "done", rust_recording_id="1")):
            rows.append({"background": invalid})
        entries = [call(0, 0, "write", {"path": "proof", "content": "never"}, {}, step=i)
                   for i in range(1, 6)]

        def footer(step, **extra):
            return meta(step, output_policy=3, rust_recording_id=str(step), **extra)

        self.write(rows, [entries[2], entries[1], footer(2), entries[4], entries[0],
                          footer(3, end="cancelled"), entries[3], footer(1),
                          meta(4, output_policy=3, rust_recording_id="1")])
        with self.calls.open("ab") as f:
            f.write(json.dumps(footer(5)).encode())  # Valid JSON, not committed.
        report = self.replay("--all")
        self.assertEqual((report["matched"], report["undetermined"], report["divergences"]),
                         (1, 4, 0), report)
        self.assertEqual([(r["run"], r["end"]) for r in report["reports"]],
                         [("3:0", "cancelled"), ("2:0", "ok"), ("5:0", None),
                          ("1:0", "ok"), ("4:0", "ok")])
        for r in report["reports"]:
            self.assertEqual(self.replay("--run", r["run"]), r)
            self.assertEqual(r["incomplete"], r["run"] != "1:0")
        self.assertEqual(report["reports"][-1]["output"], "")
        with self.calls.open("ab") as f:
            f.write(b"\n")
        self.assertTrue(self.replay("--run", "5:0")["match"])
        with self.main.open("a") as f:
            f.write(json.dumps({"background": finished(2, "done\n")}) + "\n")
        changed = self.replay("--run", "2:0")
        self.assertIs(changed["match"], False)
        self.assertEqual(changed["divergence"], "output differs")
        self.assertFalse((self.root / "proof").exists())

    def test_reused_call_id_in_one_append_keeps_each_runs_output(self):
        messages = [assistant('console.log("late")'), tool("registered"),
                    assistant('console.log("own")'), tool("own\nInbox: late")]
        results = [{"tool_call_id": "r", "background_id": "r1", "rust_recording_id": "a"},
                   {"tool_call_id": "r", "output": "own", "rust_recording_id": "b"}]
        rows = [{"messages": messages, "run_results": results,
                 "deliveries": [receipt(finished(1, "late"), "fold")]},
                {"background": finished(2, "late")}]
        calls = [meta(2, output_policy=3, rust_recording_id="b"),
                 meta(1, output_policy=3, rust_recording_id="a")]
        self.write(rows, calls)
        result = self.replay("--all")
        self.assertEqual(result["matched"], 2, result)
        self.assertEqual([r["output"] for r in result["reports"]], ["own", "late"])
        # A native footer must not silently become an unkeyed legacy one.
        del results[1]["rust_recording_id"], calls[0]["meta"]["rust_recording_id"]
        self.write(rows, calls)
        self.assertTrue(self.replay("--run", "2:0")["incomplete"])

    def test_native_background_alias_needs_verified_committed_literal(self):
        code = 'console.log((await tools.read({path:"missing"})).text)'
        rows = [{"from": 2 * i, "messages": [assistant(code), tool("registered")],
                 "run_results": [{"tool_call_id": "r", "background_id": "r1",
                                  "rust_recording_id": name}]}
                for i, name in enumerate(("early", "late"))]
        rows.extend({"background": finished(i, "saved")} for i in (2, 1))
        literal = call(0, 0, "read", {"path": "missing"}, {"text": "saved"})
        digest = hashlib.sha256(literal["result"].encode()).hexdigest()
        literal["sha256"] = digest
        alias = dict(literal, step=2, result={"same_as": digest})
        early = meta(1, output_policy=3, rust_recording_id="early")
        late = meta(2, output_policy=3, rust_recording_id="late")
        self.write(rows, [alias, late, literal, early])
        self.assertEqual(self.replay("--all")["matched"], 2)
        for source in ([literal], [literal, meta(1, rust_recording_id="late")],
                       [literal, meta(1, rust_recording_id="early", incomplete=True)],
                       [dict(literal, result='{"text":"tampered"}'), early]):
            with self.subTest(source=source):
                self.write(rows, [*source, alias, late])
                result = self.replay("--run", "2:0")
                self.assertTrue(result["incomplete"], result)
                self.assertIsNone(result["match"])
                self.assertNotIn("tampered", result["output"])

    def test_native_pure_undelivered_background_completion(self):
        self.ask(self.mock(), ['console.log("actual")'], "on")
        rows = list(map(json.loads, self.main.read_text().splitlines()))
        step = next(row for row in rows if row.get("run_results"))
        step["run_results"][0].update(background_id="r1", remaining_steps=2)
        next(m for m in step["messages"] if m["role"] == "tool")["content"] = "registered"
        event = finished(1, "summary\nactual", completion_summary="summary")
        rows.append({"background": event})
        self.main.write_text("".join(json.dumps(row) + "\n" for row in rows))
        result = self.native_replay("--run", "1:0")
        self.assertTrue(result["match"], result)
        self.assertEqual(result["output"], "summary\nactual")
        event["ok"] = event["completion"]["ok"] = False
        with self.main.open("a") as f:
            f.write(json.dumps({"background": event}) + "\n")
        self.assertIs(self.native_replay("--run", "1:0")["match"], False)

    def native_host_fixture(self, code, expected, calls, **flags):
        self.write([{"messages": [assistant(code), tool(expected)],
                     "run_results": [{"tool_call_id": "r", "rust_recording_id": "host"}]}],
                   [*calls, meta(rust_recording_id="host", output_policy=3, **flags)])

    def test_native_view_replays_metadata_and_refusal_without_images(self):
        image = {"ok": True, "path": "missing.png", "width": 640, "height": 480, "bytes": 924}
        refusal = {"ok": False, "error": "the current model does not support image input"}
        calls = [call(0, 1, "view", {"path": "missing.png"}, image),
                 call(1, 0, "view", {"path": "other.gif"}, refusal)]
        code = """const images = await Promise.all(["missing.png", "other.gif"].map(
                    path => tools.view({path}).then(result => console.log(result))));
                  undefined"""
        expected = "\n".join(json.dumps(v, separators=(",", ":")) for v in (refusal, image))
        self.native_host_fixture(code, expected, calls, rust_view_tools=True)
        report = self.replay("--run", "1:0")
        self.assertTrue(report["match"], report)
        self.assertEqual(report["output"], expected)

        script = self.root / "diagnose.js"
        script.write_text('await tools.view({path:"missing.png"})')
        diagnostic = self.replay("--run", "1:0", "--script", str(script))
        self.assertIsNone(diagnostic["match"])
        self.assertEqual(diagnostic["output"], "result: " + json.dumps(image, separators=(",", ":")))
        for path in (self.root / "missing.png", self.root / "other.gif", self.sessions / (ID + ".images")):
            self.assertFalse(path.exists())

    def test_native_view_capability_without_view_calls(self):
        code = 'await tools.sleep(0); console.log(typeof tools.view)'
        for flags, expected in [({}, "undefined"), ({"rust_view_tools": False}, "undefined"),
                                ({"rust_view_tools": True}, "function")]:
            with self.subTest(flags=flags):
                self.native_host_fixture(code, expected, [call(0, 0, "sleep", 0)], **flags)
                report = self.replay("--run", "1:0")
                self.assertTrue(report["match"], report)
                self.assertEqual(report["output"], expected)

        # Pinned non-native recordings always exposed view.
        self.fixture(code, "function", [call(0, 0, "sleep", 0), meta()])
        self.assertTrue(self.replay("--run", "1:0")["match"])

    def test_native_fetch_replays_response_without_network(self):
        # A real connection would remain queued even after the replay exits.
        with socket.create_server(("127.0.0.1", 0)) as listener:
            origin = f"http://127.0.0.1:{listener.getsockname()[1]}"
            args = {"url": origin + "/start", "raw": True, "timeout_ms": 250}
            response = {"url": origin + "/final", "status": 200,
                        "content_type": "text/plain; charset=utf-8",
                        "text": "recorded café", "truncated": False}
            code = f"console.log(await tools.fetch({json.dumps(args)}))"
            expected = json.dumps(response, ensure_ascii=False, separators=(",", ":"))
            calls = [call(0, 0, "fetch", args, response)]
            self.native_host_fixture(code, expected, calls, rust_fetch_tools=True)
            report = self.replay("--run", "1:0")
            self.assertTrue(report["match"], report)
            self.assertEqual(report["output"], expected)

            script = self.root / "unrecorded.js"
            script.write_text(f'await tools.fetch({{url:"{origin}/other",timeout_ms:250}})')
            diagnostic = self.replay("--run", "1:0", "--script", str(script))
            self.assertIn("not recorded: fetch", diagnostic["output"])
            self.assertFalse(select.select([listener], [], [], 0)[0])

            # A stray call row must not grant a missing native capability.
            self.native_host_fixture(code, expected, calls)
            script.write_text("console.log(typeof tools.fetch)")
            diagnostic = self.replay("--run", "1:0", "--script", str(script))
            self.assertEqual(diagnostic["output"], "undefined")

    def test_fetch_capability_without_fetch_calls(self):
        code = 'await tools.sleep(0); console.log(typeof tools.fetch, Object.keys(tools).slice(-2))'
        calls = [call(0, 0, "sleep", 0)]
        for flags, expected in [({}, 'undefined ["sleep","view"]'),
                                ({"rust_fetch_tools": False}, 'undefined ["sleep","view"]'),
                                ({"rust_fetch_tools": True}, 'function ["view","fetch"]')]:
            with self.subTest(flags=flags):
                self.native_host_fixture(code, expected, calls, rust_view_tools=True, **flags)
                report = self.replay("--run", "1:0")
                self.assertTrue(report["match"], report)

        self.fixture('await tools.sleep(0); console.log(typeof tools.fetch)',
                     "function", [*calls, meta()])
        self.assertTrue(self.replay("--run", "1:0")["match"])

    def test_native_mcp_and_search_capabilities(self):
        code = 'await tools.sleep(0); console.log(Object.keys(tools).slice(6))'
        for mcp, search in [(False, False), (True, False), (False, True), (True, True)]:
            with self.subTest(mcp=mcp, search=search):
                names = ["view", "fetch"]
                if mcp:
                    names.extend(["mcp", "mcp_schema"])
                if search:
                    names.append("search")
                self.native_host_fixture(code, json.dumps(names, separators=(",", ":")),
                                         [call(0, 0, "sleep", 0)], rust_view_tools=True,
                                         rust_fetch_tools=True, rust_mcp_tools=mcp,
                                         rust_search_tools=search)
                report = self.replay("--run", "1:0")
                self.assertTrue(report["match"], report)

        # Even diagnostic scripts cannot gain capabilities from stray rows.
        self.native_host_fixture(code, "unused", [
            call(0, 0, "mcp", {"tool": "fixture.echo", "arguments": {}}),
            call(1, 1, "mcp_schema", "fixture.echo"),
            call(2, 2, "search", {"query": "fixture"})])
        script = self.root / "capabilities.js"
        script.write_text("console.log(typeof tools.mcp, typeof tools.mcp_schema, typeof tools.search)")
        report = self.replay("--run", "1:0", "--script", str(script))
        self.assertEqual(report["output"], "undefined undefined undefined")

    def test_mcp_search_native_and_pinned_call_shapes_and_settlements(self):
        code = """
            const show = p => p.then(x => console.log(x), e => console.log(e.message));
            await Promise.all([
                show(tools.mcp("fixture.echo", {nested:[1, "two"]})),
                show(tools.search({query:"fixture", count:1})),
                show(tools.mcp_schema("fixture.echo")),
                show(tools.mcp("fixture.echo"))
            ]);
            undefined
        """
        expected = 'search: offline\n{"type":"object"}\nmcp: denied\n{"echo":"captured"}'
        for native in (True, False):
            with self.subTest(native=native):
                name = {"tool" if native else "name": "fixture.echo"}
                calls = [
                    dict(step=1, run=0, index=1, seq=0, name="search",
                         args={"count": 1, "query": "fixture"}, ok=False, error="offline"),
                    call(2, 1, "mcp_schema", "fixture.echo" if native else name, {"type": "object"}),
                    dict(step=1, run=0, index=3, seq=2, name="mcp",
                         args={**name, "arguments": {}}, ok=False, error="denied"),
                    call(0, 3, "mcp", {**name, "arguments": {"nested": [1, "two"]}},
                         {"echo": "captured"}),
                ]
                if native:
                    self.native_host_fixture(code, expected, calls, rust_mcp_tools=True,
                                             rust_search_tools=True)
                else:
                    self.fixture(code, expected, [*calls, meta()])
                report = self.replay("--run", "1:0")
                self.assertTrue(report["match"], report)
                self.assertEqual(report["output"], expected)

    def test_native_search_and_mcp_call_order_and_script_lookup(self):
        calls = [call(0, 0, "search", {"query": "fixture"}, {"ok": True}),
                 call(1, 1, "mcp_schema", "fixture.echo", {"type": "object"})]
        code = 'await tools.mcp_schema("fixture.echo"); await tools.search({query:"fixture"})'
        self.native_host_fixture(code, "unused", calls, rust_mcp_tools=True, rust_search_tools=True)
        report = self.replay("--run", "1:0")
        self.assertIs(report["match"], False, report)
        self.assertIn("index 0: expected name=search", report["divergence"])
        self.assertIn('actual name=mcp_schema args="fixture.echo"', report["divergence"])

        script = self.root / "lookup.js"
        script.write_text("""
            console.log(await tools.mcp_schema("fixture.echo"), await tools.search({query:"fixture"}));
            await tools.mcp("fixture.other").catch(e => console.log(e.message));
        """)
        report = self.replay("--run", "1:0", "--script", str(script))
        self.assertIsNone(report["match"])
        self.assertIn('{"type":"object"} {"ok":true}', report["output"])
        self.assertIn("not recorded: mcp", report["output"])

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

    def test_sleep_validation_precedes_record_binding(self):
        code = """
            const bad = [undefined,null,true,'1',{},[],NaN,Infinity,-Infinity,-1,.5,2147483648];
            const errors = await Promise.all(bad.map(ms =>
                tools.sleep(ms).then(() => 'accepted', e => e.message)));
            console.log(errors.length, errors.every(s =>
                s === 'sleep: ms must be an integer in 0..2147483647'));
            [await tools.sleep(-0), await tools.sleep(2147483647)]
        """
        self.fixture(code, "12 true\nresult: [null,null]",
                     [call(0, 0, "sleep", 0), call(1, 1, "sleep", 2147483647), meta()])
        report = self.replay("--run", "1:0")
        self.assertTrue(report["match"], report)
        self.assertFalse(report["uses_time"])
        script = self.root / "sleep.js"
        script.write_text("await tools.sleep(2147483647); await tools.sleep(2147483647)")
        diagnostic = self.replay("--run", "1:0", "--script", str(script))
        self.assertEqual(diagnostic["output"], "result: null")
        self.assertFalse(diagnostic["incomplete"])

    def test_worker_timer_microtask_checkpoints(self):
        code = """
            const worker = tools.read({path:'virtual'});
            await tools.sleep(0);
            const timer = tools.sleep(0);
            const chain = worker.then(r => r.text).then(x => x).then(x => x);
            console.log(await Promise.race([chain, timer.then(() => 'timer')]));
        """
        for worker_seq, winner in [(1, "worker"), (2, "timer")]:
            with self.subTest(winner=winner):
                self.fixture(code, winner, [
                    call(1, 0, "sleep", 0),
                    call(0, worker_seq, "read", {"path": "virtual"}, {"text": "worker"}),
                    call(2, 3 - worker_seq, "sleep", 0), meta()])
                report = self.replay("--run", "1:0")
                self.assertTrue(report["match"], report)
                self.assertFalse(report["incomplete"])

    def test_conversion_callbacks_drain_before_comparison(self):
        callback = """Promise.resolve().then(() => tools.sleep(0))
            .then(() => tools.read()).then(r => console.log(r.text, Date.now()));"""
        for code, end, output in [
            ("({toJSON() {" + callback + "return 7;}})", "ok", "result: 7"),
            ("throw {toString() {" + callback + "return 'original';}}", "error",
             "original\n[Run script failed. Correct the script and continue the task; "
             "this error is not a reason to end the Turn.]"),
        ]:
            with self.subTest(end=end):
                self.fixture(code, "converted 1700000000123\n" + output, [
                    call(0, 0, "sleep", 0), call(1, 1, "read", {}, {"text": "converted"}),
                    meta(end=end)])
                report = self.replay("--run", "1:0")
                self.assertTrue(report["match"], report)
                self.assertTrue(report["uses_time"])

    def test_escaped_read_and_repeated_recorded_failures(self):
        text = '你😀"\\\\\t\x00\r\n' + r'\n\u0000'
        page = {"text": text, "next_offset": None}
        message = "denied: " + text
        code = """
            const page = await tools.read();
            const errors = [];
            for (let i=0; i<2; i++) {
                try { await tools.read({path:'missing'}); }
                catch (e) { errors.push(e.message); }
            }
            [page, errors]
        """
        failed = [dict(step=1, run=0, index=i, seq=i, name="read", args={"path": "missing"},
                       ok=False, error=message) for i in (1, 2)]
        expected = json.dumps([page, ["read: " + message] * 2],
                              ensure_ascii=False, separators=(",", ":"))
        self.fixture(code, "result: " + expected, [call(0, 0, "read", {}, page), *failed, meta()])
        report = self.replay("--run", "1:0")
        self.assertTrue(report["match"], report)
        self.assertEqual(report["output"], "result: " + expected)

    def test_truncated_prefix_vs_missing_and_invalid_result(self):
        code = """try { const x = await tools.read(); console.log(typeof x, x.length); }
                  catch (e) { console.log(e.message); }"""
        row = call(0, 0, "read", {})
        row["result"] = '{"text":"' + 'x' * (1024 * 1024 - 9)
        self.fixture(code, "unused", [dict(row, truncated=True), meta()])
        report = self.replay("--run", "1:0")
        self.assertTrue(report["incomplete"])
        self.assertIsNone(report["match"])
        self.assertEqual(report["output"], "string 1048576")
        row["result"] = '{"text":'
        self.fixture(code, "unused", [row, meta()])
        self.assertTrue(self.replay("--run", "1:0")["output"].startswith("read: "))
        del row["result"]
        for ok in (True, False):
            self.fixture(code, "unused", [dict(row, ok=ok), meta()])
            report = self.replay("--run", "1:0")
            self.assertTrue(report["incomplete"])
            self.assertIsNone(report["match"])
            self.assertEqual(report["output"], "read: recorded result unavailable")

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

    def test_pinned_numbered_preview_and_console_boundary(self):
        # output.zig renderLimit keeps the small entries whole, then splits
        # 16166 bytes between head and tail, trimming partial UTF-8 bytes.
        code = 'console.log("first"); console.log("界".repeat(8000)); 42'
        expected = ("[entry 1 of 3 (console)]\nfirst\n[entry 2 of 3 (console)]\n"
                    + "界" * 2694 + "\n[7836 of 24001 bytes omitted]\n"
                    + "界" * 2694 + "\n[entry 3 of 3 (result)]\n42\n")
        self.fixture(code, expected, [meta(output_policy=2)])
        report = self.replay("--run", "1:0")
        self.assertEqual(report["output"], expected)
        self.assertIs(report["match"], True)
        self.assertFalse(report["incomplete"])

        # A console-only fast path trims the last newline before testing fit.
        self.fixture('console.log("x".repeat(16384))', "x" * 16384, [meta()])
        self.assertTrue(self.replay("--run", "1:0")["match"])

    def test_pinned_escaped_lines_and_budget(self):
        code = r'"x\n".repeat(6666) + "xx"'
        # JSON quotes and escaped newlines count toward the 20002 bytes.
        expected = ('[entry 1 of 1 (result)]\n"' + 'x\\n' * 2717
                    + '\n[3698 of 20002 bytes omitted · lines 2718–3950]\n'
                    + 'n' + 'x\\n' * 2716 + 'xx"\n')
        self.fixture(code, expected, [meta()])
        report = self.replay("--run", "1:0")
        self.assertEqual(report["output"], expected)
        self.assertTrue(report["match"])
        full = 'result: "' + 'x\\n' * 6666 + 'xx"'
        self.fixture(code, full, [meta(run_output_bytes=32768)])
        self.assertTrue(self.replay("--run", "1:0")["match"])

    def test_pinned_failure_budget_and_suffix_order(self):
        code = 'throw "z".repeat(20000)'
        summary = "Bash: 1 command completed; bash #1 exit 7."
        expected = (summary + "\n[entry 1 of 1 (error)]\n" + "z" * 8078
                    + "\n[3845 of 20000 bytes omitted]\n" + "z" * 8077
                    + "\n\n[Run script failed. Correct the script and continue the task; "
                    "this error is not a reason to end the Turn.]"
                    "\nSource: 1:0 (rerun executes from the beginning; prior effects may repeat)"
                    "\n[2 Steps left in this Turn]")
        self.write([{"source": {"step": 1, "run": 0, "code": code, "failed": True}},
                    {"messages": [assistant(code), tool(expected)],
                     "run_results": [{"tool_call_id": "r", "completion_summary": summary,
                                      "remaining_steps": 2}]}], [meta(end="error")])
        report = self.replay("--run", "1:0")
        self.assertEqual(report["output"], expected)
        self.assertIs(report["match"], True)

    def test_pinned_artifact_is_reconstructed_not_opened(self):
        token = "ghp_" + "a" * 36
        code = 'console.log("ghp_" + "a".repeat(36) + " " + "x".repeat(20000));'
        directory = self.sessions / (ID + ".outputs")

        def preview(prefix):
            archive = (prefix + " " + "x" * 20000 + "\n").encode()
            digest = hashlib.sha256(archive).hexdigest()[:32]
            footer = f"[full output: {directory / (digest + '.txt')}]"
            # One five-digit console entry reserves 81 bytes, plus footer + 2.
            keep = 16384 - 81 - len(footer.encode()) - 2
            omitted = len(archive) - keep
            return ("[entry 1 of 1 (console)]\n" + archive[:(keep + 1)//2].decode()
                    + f"\n[{omitted} of {len(archive)} bytes omitted]\n"
                    + archive[-(keep//2):].decode() + footer + "\n")

        visible = preview("[REDACTED]")
        for policy, expected in [(0, preview(token)), (2, visible)]:
            self.fixture(code, expected, [meta(output_policy=policy)])
            report = self.replay("--run", "1:0")
            self.assertIs(report["match"], True)
            self.assertEqual(report["output"], visible)
            self.assertNotIn(token, json.dumps(report))
            self.assertFalse(directory.exists())

        # Change only omitted bytes. The preview body is identical but its
        # digest must no longer compare equal, even without an artifact file.
        changed = code.replace('"x".repeat(20000)', '"x".repeat(9999)+"y"+"x".repeat(10000)')
        self.fixture(changed, visible, [meta(output_policy=2)])
        report = self.replay("--all")
        self.assertEqual((report["divergences"], report["undetermined"]), (1, 0))
        self.assertEqual(report["reports"][0]["divergence"], "output differs")
        self.assertEqual(report["reports"][0]["output"].split("[full output")[0],
                         visible.split("[full output")[0])
        self.assertFalse(directory.exists())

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

    def mock(self):
        replies, requests = [], []

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                requests.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
                if not replies:
                    self.send_error(500)
                    return
                data = json.dumps(replies.pop(0)).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()

        def close():
            server.shutdown()
            server.server_close()
            thread.join()

        self.addCleanup(close)
        return replies, requests, f"http://127.0.0.1:{server.server_port}/v1"

    def ask(self, mock, codes, record=None, resume=False, **extra):
        replies, requests, url = mock
        calls = [{"id": f"r{i}", "type": "function", "function": {
            "name": "run", "arguments": json.dumps({"code": code})}}
            for i, code in enumerate(codes)]
        if calls:
            replies.append({"choices": [{"message": {"role": "assistant", "tool_calls": calls},
                                         "finish_reason": "tool_calls"}]})
        replies.append({"choices": [{"message": {"role": "assistant", "content": "done"},
                                     "finish_reason": "stop"}]})
        env = dict(self.env, NIB_BASE_URL=url, NIB_MODEL="mock", NIB_API_KEY="test-only",
                   NO_PROXY="127.0.0.1", **extra)
        if record is None:
            env.pop("NIB_RECORD", None)
        else:
            env["NIB_RECORD"] = record
        args = ["ask", "--json"]
        if resume:
            args += ["--resume", self.id]
        result = subprocess.run([str(BIN), *args, "Calculate"], cwd=self.root, env=env,
                                text=True, capture_output=True, timeout=20)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        events = [json.loads(line) for line in result.stdout.splitlines()]
        self.id = events[0]["start"]["session_id"]
        self.main = self.sessions / (self.id + ".jsonl")
        self.calls = self.sessions / (self.id + ".calls.jsonl")
        self.assertEqual(events[-1]["end"]["text"], "done")
        self.assertFalse(replies)
        return events, requests[-1]["messages"]

    def native_replay(self, *args, ok=True):
        before = {p: p.read_bytes() for p in self.sessions.iterdir() if p.is_file()}
        proc = subprocess.run([str(BIN), "replay", self.id, *args, "--json"], cwd=self.root,
                              env=self.env, text=True, capture_output=True, timeout=10)
        self.assertEqual(proc.returncode == 0, ok, proc.stdout + proc.stderr)
        self.assertEqual(before, {p: p.read_bytes() for p in self.sessions.iterdir() if p.is_file()})
        return json.loads(proc.stdout) if ok else proc.stderr

    def test_record_then_offline_replay_exact_result(self):
        mock = self.mock()
        codes = ['console.log("计算", 6 * 7); await Promise.resolve({n:42})',
                 'console.log("before"); throw new Error("fixture")',
                 'console.log("only"); undefined',
                 'console.log("x".repeat(40000)); 7']
        events, messages = self.ask(mock, codes, "on", NIB_MAX_STEPS="3")
        tool_outputs = [msg["content"] for msg in messages if msg["role"] == "tool"]
        self.assertEqual(len(tool_outputs), 4)
        previews = [text.removesuffix("\n[2 Steps left in this Turn]") for text in tool_outputs]
        self.assertEqual(previews[0], '计算 42\nresult: {"n":42}')
        self.assertIn("Error: fixture", previews[1])
        self.assertIn("[Run script failed.", previews[1])
        self.assertIn("bytes omitted", previews[3])
        rows = [json.loads(line) for line in self.calls.read_text().splitlines()]
        self.assertEqual([(r["step"], r["run"]) for r in rows], [(1, i) for i in range(4)])
        self.assertEqual(self.calls.stat().st_mode & 0o777, 0o600)
        for row in rows:
            self.assertGreater(row["meta"]["start_ms_epoch"], 0)
            self.assertGreaterEqual(row["meta"]["elapsed_ms"], 0)
            self.assertEqual(row["meta"]["run_output_bytes"], 32768)
        exact = rows[0]["meta"]["rust_pure"]["result"]
        self.assertEqual(exact["console"], "计算 42\n")
        self.assertEqual(exact["value"], '{"n":42}')
        self.assertEqual(exact["console_bytes"], len(exact["console"].encode()))
        self.assertEqual(rows[1]["meta"]["end"], "error")
        self.assertIn(rows[1]["meta"]["rust_pure"]["result"]["error"], previews[1])
        self.assertEqual(rows[3]["meta"]["rust_pure"]["result"]["console"], "x" * 40000 + "\n")
        self.assertEqual(rows[3]["meta"]["rust_pure"]["result"]["value"], "7")
        # Offline process is not given a base URL, model or key.
        report = self.native_replay("--all")
        self.assertEqual((report["total"], report["matched"], report["undetermined"]), (4, 4, 0), report)
        self.assertEqual(report["reports"][0]["output"], tool_outputs[0])
        self.assertEqual(previews[2], "only")
        self.assertEqual(report["reports"][2]["output"], tool_outputs[2])
        self.assertEqual(report["reports"][3]["output"], tool_outputs[3])
        reference = previews[3].splitlines()[-1]
        self.assertTrue(reference.startswith("[full output: "))
        archive = Path(reference[len("[full output: "):-1])
        self.assertEqual(archive.parent, self.sessions / (self.id + ".outputs"))
        self.assertEqual(archive.read_text(), "x" * 40000 + "\nresult: 7\n")
        self.assertEqual([event["run_end"]["output"] for event in events if "run_end" in event],
                         [r["output"] for r in report["reports"]])
        self.assertEqual(self.native_replay("--run", "1:0"), report["reports"][0])
        script = self.root / "diagnose.js"
        script.write_text('console.log(Date.now(), Math.random(), Object.keys(tools)); 2+3')
        diagnostic = self.native_replay("--run", "1:0", "--script", str(script))
        self.assertIsNone(diagnostic["match"])
        self.assertTrue(diagnostic["uses_time"])
        self.assertTrue(diagnostic["uses_random"])
        self.assertTrue(exact["view_tools"])
        self.assertIn(' ["read","write","edit","glob","grep","sleep","llm","agent","wait","stop","view"]\nresult: 5', diagnostic["output"])
        # Historical pure Runs did not have view, even in a vision Session.
        del exact["view_tools"]
        self.calls.write_text("".join(json.dumps(row) + "\n" for row in rows))
        diagnostic = self.native_replay("--run", "1:0", "--script", str(script))
        self.assertIn(' ["read","write","edit","glob","grep","sleep","llm","agent","wait","stop"]\nresult: 5', diagnostic["output"])
        self.assertEqual(len(mock[1]), 2)

    def test_live_masking_and_native_policy_compatibility(self):
        mock = self.mock()
        token = "ghp_" + "a" * 36
        codes = [
            "let t='ghp_'+'a'.repeat(36); console.log(t); ({key:'\\n'+t})",
            "throw new Error('sk-proj-'+'b'.repeat(24))",
        ]
        events, messages = self.ask(mock, codes, "on")
        preview = [e["run_end"]["output"] for e in events if "run_end" in e]
        self.assertIn("[REDACTED]", preview[0])
        self.assertIn("[REDACTED]", preview[1])
        for text in [json.dumps(events), json.dumps(messages), self.main.read_text()]:
            self.assertNotIn(token, text)
            self.assertNotIn("sk-proj-" + "b" * 24, text)
        rows = [json.loads(line) for line in self.calls.read_text().splitlines()]
        self.assertEqual([r["meta"]["output_policy"] for r in rows], [3, 3])
        self.assertEqual(rows[0]["meta"]["rust_pure"]["result"]["console"], token + "\n")
        self.assertIn("sk-proj-" + "b" * 24, rows[1]["meta"]["rust_pure"]["result"]["error"])
        report = self.native_replay("--all")
        self.assertEqual((report["matched"], report["undetermined"]), (2, 0), report)
        self.assertEqual([r["output"] for r in report["reports"]], preview)

        # Pre-redaction native logs retain their historical raw comparison,
        # but replay must not show their credentials to the user.
        main = [json.loads(line) for line in self.main.read_text().splitlines()]
        for row in main:
            for msg in row.get("messages", []):
                if msg.get("role") == "tool" and msg["tool_call_id"] == "r0":
                    result = {"ok": True, "logs": token + "\n",
                              "value": json.dumps({"key": "\n" + token}, separators=(",", ":")),
                              "truncated": False}
                    msg["content"] = json.dumps(result, separators=(",", ":"), ensure_ascii=False)
        rows[0]["meta"]["output_policy"] = 0
        self.write(main, rows)
        report = self.native_replay("--run", "1:0")
        self.assertTrue(report["match"], report)
        self.assertNotIn(token, report["output"])
        self.assertEqual(report["output"], preview[0])

    def test_missing_recording_explains_opt_in(self):
        mock = self.mock()
        self.ask(mock, ["1+2"])
        missing_file = self.native_replay("--all", ok=False)
        self.ask(mock, ["2+3"], "on", resume=True)
        missing_key = self.native_replay("--run", "1:0", ok=False)
        for stderr in (missing_file, missing_key):
            self.assertIn("ReplayMetadataNotFound", stderr)
            self.assertIn("No replay recording", stderr)
            self.assertIn("enabled when the original Run executes", stderr)

        report = self.native_replay("--all")
        self.assertEqual((report["total"], report["matched"]), (1, 1))
        self.assertTrue(self.native_replay("--run", "3:0")["match"])

    def test_invalid_recording_is_not_reported_as_missing(self):
        self.fixture("1+2", "3", [{}])
        for contents in (b"{}\n", b"\xff\n"):
            self.calls.write_bytes(contents)
            stderr = self.command("--all", ok=False).stderr
            self.assertNotIn("ReplayMetadataNotFound", stderr)
            self.assertNotIn("No replay recording", stderr)

    def test_record_opt_in_resume_and_orphan_recovery(self):
        mock = self.mock()
        self.ask(mock, ["1+2"])
        self.assertFalse(self.calls.exists())
        self.ask(mock, ["2+3"], "on", resume=True)
        retained = self.calls.read_bytes()
        row = json.loads(retained)
        self.assertEqual((row["step"], row["run"]), (3, 0))
        # Simulate an ahead-of-main footer and a torn tail. Disabled resume
        # must not touch these bytes, even when reusing the orphan's locator.
        orphan = dict(row, step=5)
        self.calls.write_bytes(retained + json.dumps(orphan).encode() + b"\n")
        before = self.calls.read_bytes()
        self.ask(mock, ["3+4"], "off", resume=True)
        self.assertEqual(self.calls.read_bytes(), before)
        stale = self.native_replay("--run", "5:0")
        self.assertTrue(stale["incomplete"])
        self.assertIsNone(stale["match"])
        # First recording after resume removes the uncommitted suffix and
        # partial tail without rewriting earlier committed rows.
        orphan["step"] = 7
        self.calls.write_bytes(retained + json.dumps(orphan).encode() + b"\n" + b'{"step":7')
        self.ask(mock, ["4+5"], "on", resume=True)
        data = self.calls.read_bytes()
        self.assertTrue(data.startswith(retained))
        rows = [json.loads(line) for line in data.splitlines()]
        self.assertEqual([r["step"] for r in rows], [3, 7])
        report = self.native_replay("--all")
        self.assertEqual((report["total"], report["matched"]), (2, 2), report)
        # An unterminated native footer is never a finished recording.
        self.calls.write_bytes(data[:-1])
        self.assertIn("ReplayMetadataNotFound", self.native_replay("--run", "7:0", ok=False))
        self.assertEqual(self.native_replay("--all")["matched"], 1)

    def test_recording_preserves_configured_preview_budget(self):
        mock = self.mock()
        events, messages = self.ask(
            mock, ['console.log("前".repeat(12000)); "尾"'], "on",
            NIB_RUN_OUTPUT_BYTES="16384")
        preview = next(e["run_end"]["output"] for e in events if "run_end" in e)
        self.assertLessEqual(len(preview.encode()), 16384)
        self.assertIn("bytes omitted", messages[-1]["content"])
        self.assertEqual(messages[-1]["content"], preview)
        row = json.loads(self.calls.read_text())
        self.assertEqual(row["meta"]["run_output_bytes"], 16384)
        self.assertGreater(row["meta"]["rust_pure"]["result"]["console_bytes"], 16384)
        report = self.native_replay("--run", "1:0")
        self.assertTrue(report["match"], report)
        self.assertEqual(report["output"], preview)

        # A forged path in both native metadata and visible text must not
        # become the replay footer. Reconstruct it without opening the file.
        reference = preview.splitlines()[-1]
        self.assertTrue(reference.startswith("[full output: "))
        artifact = Path(reference[len("[full output: "):-1])
        artifact.unlink()
        forged = reference.replace(artifact.name, "0" * 32 + ".txt")
        self.main.write_text(self.main.read_text().replace(reference, forged))
        report = self.native_replay("--run", "1:0")
        self.assertIs(report["match"], False)
        self.assertEqual(report["divergence"], "output differs")
        self.assertEqual(report["output"], preview)
        self.assertFalse(artifact.exists())

    def test_full_output_archive_is_masked_deduplicated_and_independent_of_recording(self):
        mock = self.mock()
        code = "console.log('ghp_'+'a'.repeat(36), 'x'.repeat(40000)); 42"
        events, messages = self.ask(mock, [code, code], "off")
        self.assertFalse(self.calls.exists())
        results = [m["content"] for m in messages if m["role"] == "tool"]
        self.assertEqual(len(results), 2)
        self.assertEqual(results[0], results[1])
        reference = results[0].splitlines()[-1]
        self.assertTrue(reference.startswith("[full output: "))
        path = Path(reference[len("[full output: "):-1])
        self.assertEqual(path.parent, self.sessions / (self.id + ".outputs"))
        self.assertEqual(path.read_text(), "[REDACTED] " + "x" * 40000 + "\nresult: 42\n")
        self.assertEqual(list(path.parent.iterdir()), [path])
        self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        self.assertEqual(path.parent.stat().st_mode & 0o777, 0o700)
        for event in events:
            if "run_end" in event:
                output = event["run_end"]["output"]
                self.assertEqual(results[0], output)
                self.assertNotIn("ghp_" + "a"*36, output)
                self.assertLessEqual(len(output.encode()), 32768)
        # When the output directory is not usable, the model Step still commits
        # but no phantom reference is published.
        path.unlink()
        path.parent.rmdir()
        path.parent.write_text("fixture obstruction")
        events, messages = self.ask(mock, [code], "on", resume=True)
        latest = messages[-1]["content"]
        self.assertNotIn("[full output:", latest)
        self.assertIn("bytes omitted", latest)
        self.assertEqual(path.parent.read_text(), "fixture obstruction")
        self.assertTrue(self.native_replay("--run", "3:0")["match"])

    def test_recording_failure_is_nonfatal(self):
        mock = self.mock()
        self.ask(mock, ["10+1"], "off")
        self.calls.mkdir()
        _, messages = self.ask(mock, ['console.log("arithmetic"); 11+1'], "on", resume=True)
        self.assertTrue(self.calls.is_dir())
        self.assertEqual(messages[-1]["content"], "arithmetic\nresult: 12")

    def test_native_recording_incomplete_and_output_divergence(self):
        mock = self.mock()
        self.ask(mock, ["7*6"], "on")
        row = json.loads(self.calls.read_text())
        row["meta"]["rust_pure"]["result"]["value"] = "41"
        self.calls.write_text(json.dumps(row) + "\n")
        report = self.native_replay("--run", "1:0")
        self.assertIs(report["match"], False)
        self.assertEqual(report["divergence"], "output differs")
        row["meta"]["incomplete"] = True
        self.calls.write_text(json.dumps(row) + "\n")
        report = self.native_replay("--run", "1:0")
        self.assertTrue(report["incomplete"])
        self.assertIsNone(report["match"])

    def test_invalid_arguments(self):
        for args in [(),("--run","0:0"),("--all","--run","1:0"),("--run","1:-1"),("--all","--json","--json"),("--all","--script","x")]:
            self.command(*args,ok=False)


if __name__ == "__main__":
    unittest.main()
