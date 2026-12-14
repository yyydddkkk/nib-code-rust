"""Session MCP over real loopback POSTs; no external provider or settings."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import base64
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import threading
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import test_loop


class SessionMcp(unittest.TestCase):
    tearDown = test_loop.LoopTest.tearDown
    invoke = test_loop.LoopTest.invoke

    def setUp(self):
        test_loop.LoopTest.setUp(self)
        self.env.update(NIB_PROVIDER="chat_completions", CODEX_HOME=str(self.tmp / "codex"))
        self.posts = []
        self.redirect = False
        self.legacy = False
        self.sse = None  # default: only calls stream, with a change notification
        self.paginate = False
        self.cycle = False
        self.stall = None
        self.stalled = threading.Event()
        self.disconnected = threading.Event()
        self.extra_content = []
        test = self

        class MCP(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                rpc = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                test.posts.append((self.path, self.headers, rpc))
                if test.redirect:
                    self.send_response(307)
                    self.send_header("Location", "/forbidden")
                    self.end_headers()
                    return
                method = rpc["method"]
                if method == test.stall:
                    test.stalled.set()
                    self.connection.settimeout(10)
                    if not self.connection.recv(1):
                        test.disconnected.set()
                    return
                status = 200
                error = None
                if method == "server/discover" and test.legacy:
                    status = 400
                    error = {"code": -32602, "message": "Initialize first"}
                elif method == "initialize" and test.legacy:
                    result = {"protocolVersion": "2025-11-25"}
                elif method == "notifications/initialized" and test.legacy:
                    self.send_response(202)
                    self.end_headers()
                    return
                elif method == "server/discover":
                    result = {"supportedVersions": ["2026-07-28"]}
                elif method == "tools/list":
                    version = sum(r["method"] == method for _, _, r in test.posts)
                    schema = {"type": "object", "title": f"version {version}",
                              "properties": {"q": {"type": "string", "x-mcp-header": "Query"}},
                              "required": ["q"]}
                    result = {"tools": [{"name": "find", "description": "Search fixture.",
                                         "inputSchema": schema}]}
                    if test.paginate:
                        if rpc["params"].get("cursor") == "page2":
                            result = {"tools": [{"name": "second", "inputSchema": {}}]}
                            if test.cycle:
                                result["nextCursor"] = "page2"
                        else:
                            result["tools"][0]["description"] += " Unneeded detail."
                            result["nextCursor"] = "page2"
                elif method == "tools/call":
                    query = rpc["params"]["arguments"].get("q")
                    result = {"content": [{"type": "text", "text": "fixture answer"}, *test.extra_content],
                              "structuredContent": {"count": 42}}
                    if query == "fail":
                        result["isError"] = True
                    elif query == "rpc":
                        error = {"code": -32000, "message": "mock RPC failure"}
                    elif query == "invalid":
                        result["isError"] = "false"
                else:
                    self.send_error(400)
                    return
                reply = {"jsonrpc": "2.0", "id": rpc["id"]}
                reply.update({"error": error} if error else {"result": result})
                if method == "tools/call" and query == "both":
                    reply["error"] = {"code": -32000, "message": "ambiguous"}
                body = json.dumps(reply)
                media = "application/json"
                if test.sse is None and method == "tools/call":
                    media = "text/event-stream"
                    notice = {"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}
                    body = f"data: {json.dumps(notice)}\n\ndata: {body}\n\n"
                elif test.sse and status == 200:
                    media = "text/event-stream; charset=utf-8"
                    body = f": keep alive\r\n\r\nevent: message\r\ndata: {body}\r\n\r\n"
                data = body.encode()
                self.send_response(status)
                if method == "initialize":
                    self.send_header("Mcp-Session-Id", "mock-session")
                self.send_header("Content-Type", media)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        mcp = ThreadingHTTPServer(("127.0.0.1", 0), MCP)
        thread = threading.Thread(target=mcp.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(mcp.server_close)
        self.addCleanup(mcp.shutdown)
        self.url = f"http://127.0.0.1:{mcp.server_port}/mcp?fixture=1"
        self.data = Path(self.env["NIB_HOME"])
        self.data.mkdir()
        (self.data / "config.toml").write_text(
            f'[mcp]\ndocs = true\n[mcp.docs]\nurl = "{self.url}"\n')

    def run_js(self, code):
        self.replies.extend([test_loop.run_call(code), test_loop.answer("done")])
        result = self.invoke("ask", "--json", "Search fixture")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(len(self.requests), 2)
        events = list(map(json.loads, result.stdout.splitlines()))
        run, = [event["run_end"] for event in events if "run_end" in event]
        self.assertTrue(run["ok"], run)
        tool, = [m for m in self.requests[1][2]["messages"] if m["role"] == "tool"]
        self.assertEqual(tool["content"], run["output"])
        return events[0]["start"]["session_id"], json.loads(run["output"].removeprefix("result: "))

    def assert_unavailable(self):
        _, kinds = self.run_js("[typeof tools.mcp, typeof tools.mcp_schema]")
        self.assertEqual(kinds, ["undefined", "undefined"])
        self.assertNotIn("<mcp_tools>", self.requests[0][2]["messages"][0]["content"])
        self.assertEqual(self.posts, [])

    def test_config_is_not_a_grant(self):
        self.assertNotIn("NIB_MCP_HTTP", self.env)
        self.assert_unavailable()

    def test_same_origin_different_query_is_not_authorized(self):
        self.env["NIB_MCP_HTTP"] = self.url.replace("fixture=1", "fixture=2")
        self.assert_unavailable()

    def test_disabled_mcp_and_resumed_session_require_live_grant(self):
        self.env["NIB_MCP_HTTP"] = self.url
        code = "typeof tools.mcp"
        sid, kind = self.run_js(code)
        self.assertEqual(kind, "function")
        self.posts.clear()
        config = self.data / "config.toml"
        original = config.read_text()
        for enabled, grant in [(True, False), (False, True)]:
            with self.subTest(enabled=enabled, grant=grant):
                config.write_text(original if enabled else original.replace("true", "false"))
                if grant:
                    self.env["NIB_MCP_HTTP"] = self.url
                else:
                    self.env.pop("NIB_MCP_HTTP", None)
                self.replies.extend([test_loop.run_call(code), test_loop.answer("done")])
                resumed = self.invoke("ask", "--json", "--resume", sid, "continue")
                self.assertEqual(resumed.returncode, 0, resumed.stderr)
                events = list(map(json.loads, resumed.stdout.splitlines()))
                run, = [e["run_end"] for e in events if "run_end" in e]
                self.assertEqual(run["output"], 'result: "undefined"')
                self.assertEqual(self.posts, [])

    @unittest.skipUnless(os.name == "posix", "Session image storage requires Unix")
    def test_mcp_images_share_view_budget_and_replay_metadata_only(self):
        from test_user_images import png
        self.env.update(NIB_PROVIDER="site", NIB_MCP_HTTP=self.url, NIB_RECORD="on")
        with (self.data / "config.toml").open("a") as config:
            config.write('\n[providers.site]\nprotocol="chat_completions"\n'
                         f'base_url="{self.env.pop("NIB_BASE_URL")}"\n'
                         'model="mock"\ncontext_window=128000\nvision=true\napi_key_env="NIB_API_KEY"\n')
        data = png((20, 30, 40))
        encoded = base64.b64encode(data).decode()
        (self.cwd / "a.png").write_bytes(data)
        self.extra_content = [{"type":"image", "data":"bad"}] + [
            {"type":"image", "data":encoded, "mimeType":"image/png"}] * 4
        sid, value = self.run_js("""
            await tools.view({path:"a.png"});
            await tools.mcp("docs.find", {q:"picture"})
        """)
        self.assertEqual(value["content"].splitlines(),
                         ["fixture answer", "[image omitted: InvalidImage]"] +
                         ["[image attached]"] * 3 + ["[image omitted: Run image limit]"])
        self.assertEqual(json.dumps(self.requests[-1][2]).count(encoded), 4)
        log = self.data / "sessions" / (sid + ".jsonl")
        self.assertNotIn(encoded, log.read_text())
        self.assertNotIn(encoded, log.with_suffix(".calls.jsonl").read_text())
        stored, = log.with_suffix(".images").iterdir()
        stored.unlink()
        del self.env["NIB_MCP_HTTP"]
        self.posts.clear()
        replay = self.invoke("replay", sid, "--all", "--json")
        self.assertEqual(replay.returncode, 0, replay.stderr)
        self.assertEqual(json.loads(replay.stdout)["matched"], 1)
        self.assertEqual(self.posts, [])
        self.assertFalse(stored.exists())

    def test_http_json_sse_and_legacy(self):
        self.env["NIB_MCP_HTTP"] = self.url
        self.paginate = True
        for legacy in (False, True):
            for sse in (False, True):
                with self.subTest(legacy=legacy, sse=sse):
                    self.legacy, self.sse = legacy, sse
                    self.posts.clear()
                    self.requests.clear()
                    _, values = self.run_js("""
                        const call = q => tools.mcp("docs.find", {q});
                        [await tools.mcp_schema("docs.second"), await call("hello"),
                         await call("fail"), await call("rpc"), await call("again")]
                    """)
                    system = self.requests[0][2]["messages"][0]["content"]
                    self.assertIn("docs.find(q: string) — Search fixture.", system)
                    self.assertIn("docs.second()", system)
                    self.assertNotIn("Unneeded detail", system)
                    success = {"ok": True, "content": "fixture answer",
                               "structured": {"count": 42}, "error": None}
                    self.assertEqual(values, [{}, success,
                        dict(success, ok=False, error="fixture answer"),
                        {"ok": False, "content": "", "error": "mock RPC failure"}, success])
                    start = ["server/discover"]
                    if legacy:
                        start += ["initialize", "notifications/initialized"]
                    self.assertEqual([r["method"] for _, _, r in self.posts],
                                     start + ["tools/list"] * 2 + start + ["tools/call"] * 4)
                    self.assertEqual(self.posts[len(start)+1][2]["params"]["cursor"], "page2")
                    for path, headers, rpc in self.posts:
                        self.assertEqual(path, "/mcp?fixture=1")
                        self.assertNotIn("Authorization", headers)
                        self.assertNotIn("Cookie", headers)
                        method = rpc["method"]
                        if legacy and method != "server/discover":
                            self.assertNotIn("_meta", rpc["params"])
                            self.assertNotIn("Mcp-Method", headers)
                            self.assertNotIn("Mcp-Param-Query", headers)
                            self.assertEqual(headers["Mcp-Protocol-Version"], "2025-11-25")
                            if method == "initialize":
                                self.assertEqual(rpc["params"]["capabilities"], {})
                                self.assertNotIn("Mcp-Session-Id", headers)
                            else:
                                self.assertEqual(headers["Mcp-Session-Id"], "mock-session")
                            if method == "notifications/initialized":
                                self.assertNotIn("id", rpc)
                        else:
                            self.assertNotIn("Mcp-Session-Id", headers)
                            self.assertEqual(headers["Mcp-Method"], method)
                            meta = rpc["params"]["_meta"]
                            self.assertEqual(meta["io.modelcontextprotocol/protocolVersion"],
                                             "2026-07-28")
                            if method == "tools/call":
                                self.assertEqual(headers["Mcp-Name"], "find")
                                self.assertEqual(headers["Mcp-Param-Query"],
                                                 rpc["params"]["arguments"]["q"])

    def test_malformed_replies_are_not_tool_success(self):
        self.env["NIB_MCP_HTTP"] = self.url
        for self.sse in (False, True):
            with self.subTest(sse=self.sse):
                self.requests.clear()
                _, values = self.run_js("""
                    const call = q => tools.mcp("docs.find", {q});
                    [await call("both"), await call("invalid"), await call("ok")]
                """)
                self.assertEqual(values[:2], [
                    {"ok": False, "content": "", "error": "InvalidJsonRpc"},
                    {"ok": False, "content": "", "error": "InvalidResponse"}])
                self.assertTrue(values[2]["ok"])

    def test_list_changed_refreshes_all_pages_and_cached_miss_retries_once(self):
        self.env["NIB_MCP_HTTP"] = self.url
        self.paginate = True
        _, values = self.run_js("""
            const find = async () => (await tools.mcp_schema("docs.find")).title;
            const before = await find();
            await tools.mcp("docs.find", {q:"change"});
            [before, await find(), await tools.mcp_schema("docs.second"),
             await tools.mcp_schema("docs.missing"), await find()]
        """)
        self.assertEqual(values, ["version 1", "version 3", {},
                          {"ok": False, "content": "", "error": "UnknownTool"}, "version 5"])
        self.assertEqual([r["params"].get("cursor") for _, _, r in self.posts
                          if r["method"] == "tools/list"], [None, "page2"] * 3)

    def test_repeated_cursor_never_publishes_partial_catalog(self):
        self.env["NIB_MCP_HTTP"] = self.url
        self.paginate = self.cycle = True
        _, failure = self.run_js('await tools.mcp("docs.find", {q:"never"})')
        self.assertEqual(failure["error"], "RepeatedCursor")
        system = self.requests[0][2]["messages"][0]["content"]
        self.assertIn("docs: failed: RepeatedCursor", system)
        self.assertNotIn("docs.find(", system)
        self.assertEqual([r["method"] for _, _, r in self.posts],
                         ["server/discover", "tools/list", "tools/list"] * 2)

    def test_prompt_timeout_drops_stalled_listing(self):
        self.env["NIB_MCP_HTTP"] = self.url
        self.stall = "tools/list"
        self.replies.append(test_loop.answer("done"))
        result = self.invoke("ask", "--json", "Search fixture")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue(self.disconnected.wait(1))
        self.assertIn("docs: failed: Timeout", self.requests[0][2]["messages"][0]["content"])

    @unittest.skipUnless(os.name == "posix", "SIGINT")
    def test_interrupt_drops_live_call(self):
        self.env["NIB_MCP_HTTP"] = self.url
        self.stall = "tools/call"
        self.replies.append(test_loop.run_call('await tools.mcp("docs.find", {q:"stall"})'))
        process = subprocess.Popen([str(test_loop.BIN), "ask", "--json", "Search fixture"],
                                   cwd=self.cwd, env=self.env, text=True,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            self.assertTrue(self.stalled.wait(5))
            process.send_signal(signal.SIGINT)
            out, err = process.communicate(timeout=5)
            self.assertTrue(self.disconnected.wait(1))
            self.assertNotEqual(process.returncode, 0, out + err)
            self.assertIn("canceled", out.lower(), out + err)
            self.assertEqual(len(self.requests), 1)
        finally:
            if process.poll() is None:
                process.kill()
                process.communicate()

    def test_reject_redirect(self):
        self.redirect = True
        self.env["NIB_MCP_HTTP"] = self.url
        self.replies.append(test_loop.answer("done"))
        result = self.invoke("ask", "--json", "Search fixture")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual([p for p, _, _ in self.posts], ["/mcp?fixture=1"])
        self.assertIn("docs: failed: InvalidResponse", self.requests[0][2]["messages"][0]["content"])

    def test_discovery_call_invalidation_and_offline_replay(self):
        self.env.update(NIB_MCP_HTTP=self.url, NIB_RECORD="on")
        sid, values = self.run_js("""
            const first = await tools.mcp_schema("docs.find");
            const answer = await tools.mcp("docs.find", {q:"local"});
            const second = await tools.mcp_schema("docs.find");
            const cached = await tools.mcp_schema("docs.find");
            [first.title, answer, second.title, cached.title]
        """)
        self.assertIn("docs.find(q: string) — Search fixture.",
                      self.requests[0][2]["messages"][0]["content"])
        self.assertEqual(values, ["version 1", {"ok": True, "content": "fixture answer",
                                                "structured": {"count": 42}, "error": None},
                                  "version 2", "version 2"])
        self.assertEqual([rpc["method"] for _, _, rpc in self.posts],
                         ["server/discover", "tools/list", "server/discover", "tools/call", "tools/list"])
        for path, headers, rpc in self.posts:
            self.assertEqual(path, "/mcp?fixture=1")
            self.assertNotIn("Authorization", headers)
            self.assertNotIn("Cookie", headers)
            self.assertEqual(headers["Mcp-Method"], rpc["method"])
        _, headers, rpc = self.posts[3]
        self.assertEqual(headers["Mcp-Param-Query"], "local")
        self.assertEqual(rpc["params"]["name"], "find")
        self.assertEqual(rpc["params"]["arguments"], {"q": "local"})

        del self.env["NIB_MCP_HTTP"]
        self.posts.clear()
        replay = self.invoke("replay", sid, "--all", "--json")
        self.assertEqual(replay.returncode, 0, replay.stdout + replay.stderr)
        report = json.loads(replay.stdout)
        self.assertEqual((report["total"], report["matched"]), (1, 1), report)
        self.assertEqual(self.posts, [])
        self.assertEqual(len(self.requests), 2)


if __name__ == "__main__":
    unittest.main()
