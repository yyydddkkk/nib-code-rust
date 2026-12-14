"""Real ask/Run/search round trips; only synthetic loopback provider traffic."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest

import test_provider_protocols as wire

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import test_loop

KEY = "synthetic-search-key"
ACCOUNT = "synthetic-search-account"
HIT = {"title": "A", "url": "https://example.invalid/a"}
CODE = 'await tools.search({query:"zig", count:1})'


def sse(events):
    return b"".join(("data: " + json.dumps(event) + "\n\n").encode() for event in events)


def model_reply(provider, code, first):
    if provider == "deepseek":
        reply = test_loop.run_call(code) if first else test_loop.answer("done")
        return "application/json", json.dumps(reply).encode()
    if provider == "anthropic":
        events = wire.messages(first)
        args = json.dumps({"code": code})
        parts = iter([args[:9], args[9:]])
        for event in events:
            delta = event.get("delta", {})
            if "partial_json" in delta:
                delta["partial_json"] = next(parts)
    else:
        events = wire.responses(first, custom=provider == "openai", code=code)
    return "text/event-stream", sse(events)


class SessionSearch(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="nib-session-search-")
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.posts = []
        self.searches = []
        self.redirects = []
        self.replies = []
        test = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                test.redirects.append(self.path)
                self.send_error(404)

            def do_POST(self):
                if self.path == "/redirect":
                    return self.do_GET()
                request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                status = 200
                if self.path.endswith("/tools/search") or any(
                    tool.get("type", "").startswith("web_search") for tool in request.get("tools", [])
                ):
                    test.searches.append((self.path, self.headers, request))
                    if not test.replies:
                        self.send_error(400)
                        return
                    status, payload = test.replies.pop(0)
                    kind = self.headers["Accept"]
                else:
                    test.posts.append(request)
                    kind, payload = model_reply(test.provider, test.code, len(test.posts) == 1)
                self.send_response(status)
                if status == 307:
                    self.send_header("Location", test.origin + "/redirect")
                self.send_header("Content-Type", kind)
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                # An excessive announced length must be rejected without a body.
                if len(payload) <= 8 * 1024 * 1024:
                    self.wfile.write(payload)

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, args=(.02,), daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        self.origin = f"http://127.0.0.1:{server.server_port}"
        self.env = {k: os.environ[k] for k in ("PATH", "LANG", "SYSTEMROOT", "WINDIR") if k in os.environ}
        self.env.update(HOME=str(self.root), USERPROFILE=str(self.root),
                        CODEX_HOME=str(self.root / "codex"), NIB_HOME=str(self.root / "nib"),
                        NIB_BASE_URL=self.origin + "/tenant/", NIB_RECORD="on",
                        NIB_CODEX_TRANSPORT="sse", NIB_CODEX_RUN_TOOL="function")

    def invoke(self, *args):
        result = subprocess.run([str(wire.BIN), *args], env=self.env, cwd=self.root,
                                capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for secret in (KEY, ACCOUNT):
            self.assertNotIn(secret, result.stdout + result.stderr)
        return result.stdout

    def ask(self, provider, code=CODE, enabled=True):
        self.provider, self.code = provider, code
        self.env["NIB_PROVIDER"] = provider
        if enabled:
            self.env["NIB_WEB_SEARCH"] = "on"
        if provider == "codex":
            home = Path(self.env["CODEX_HOME"])
            home.mkdir()
            (home / "auth.json").write_text(json.dumps({"tokens": {
                "access_token": KEY, "account_id": ACCOUNT, "refresh_token": "synthetic-refresh"}}))
        else:
            self.env[provider.upper() + "_API_KEY"] = KEY
        expected_searches = len(self.replies)
        events = list(map(json.loads, self.invoke("ask", "--json", "search").splitlines()))
        self.assertEqual(len(self.searches), expected_searches)
        self.assertEqual(len(self.posts), 2)
        self.assertEqual(self.replies, [])
        self.assertEqual(self.redirects, [])
        self.sid = events[0]["start"]["session_id"]
        run, = [event["run_end"] for event in events if "run_end" in event]
        self.assertTrue(run["ok"], run)
        return json.loads(run["output"].removeprefix("result: "))

    def check_request(self, path, accept="application/json"):
        actual, headers, body = self.searches[0]
        self.assertEqual(actual, "/tenant" + path)
        self.assertEqual(headers["Accept"], accept)
        self.assertEqual(headers["Content-Type"], "application/json")
        if self.provider == "anthropic":
            self.assertEqual(headers["x-api-key"], KEY)
            self.assertEqual(headers["anthropic-version"], "2023-06-01")
            self.assertNotIn("authorization", headers)
        else:
            self.assertEqual(headers["authorization"], "Bearer " + KEY)
        if self.provider == "codex":
            self.assertEqual(headers["chatgpt-account-id"], ACCOUNT)
            self.assertEqual(headers["openai-beta"], "responses=experimental")
            self.assertEqual(headers["originator"], "nib")
        else:
            self.assertNotIn("chatgpt-account-id", headers)
        return body

    def responses(self, provider):
        items = [{"type": "web_search_call", "action": {"sources": [{"url": "other"}, HIT]}},
                 {"type": "message", "content": [{"text": "found", "annotations": [
                     dict(HIT, type="url_citation")]}]}]
        self.replies.append((200, sse({"type": "response.output_item.done", "item": i} for i in items)))
        self.assertEqual(self.ask(provider), dict(ok=True, answer="found", results=[dict(HIT, summary="")]))
        body = self.check_request("/codex/responses" if provider == "codex" else "/responses",
                                  "text/event-stream")
        self.assertEqual(body, {
            "model": "gpt-6-luna", "instructions": "Search the web and answer concisely, citing sources.",
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "zig"}]}],
            "tools": [{"type": "web_search", "search_context_size": "high"}],
            "tool_choice": "required", "include": ["web_search_call.action.sources"],
            "store": False, "stream": True})

    def test_openai(self):
        self.responses("openai")

    def test_codex(self):
        self.responses("codex")

    def test_anthropic(self):
        reply = {"content": [{"type": "web_search_tool_result", "content": [dict(HIT, page_age="today")]},
                             {"type": "text", "text": "found", "citations": [dict(HIT, cited_text="quote")]}]}
        self.replies.append((200, json.dumps(reply).encode()))
        self.assertEqual(self.ask("anthropic"), dict(ok=True, answer="found",
                                                    results=[dict(HIT, date="today", summary="quote")]))
        self.assertEqual(self.check_request("/v1/messages"), {
            "model": "claude-haiku-5-5", "max_tokens": 4096,
            "messages": [{"role": "user", "content": "zig"}],
            "tools": [{"type": "web_search_20250305", "name": "web_search", "max_uses": 5}]})

    def test_deepseek_and_offline_replay(self):
        self.replies.append((200, json.dumps({"results": [dict(HIT, snippet="snippet")]}).encode()))
        found = self.ask("deepseek", 'await tools.search({query:"zig"})')
        self.assertEqual(found, dict(ok=True, results=[dict(HIT, summary="snippet")]))
        self.assertEqual(self.check_request("/v1/tools/search"), {"query": "zig", "count": 10})
        self.assertEqual(json.loads(self.posts[-1]["messages"][-1]["content"].removeprefix("result: ")), found)
        del self.env["NIB_WEB_SEARCH"], self.env["DEEPSEEK_API_KEY"]
        report = json.loads(self.invoke("replay", self.sid, "--all", "--json"))
        self.assertEqual((report["total"], report["matched"], report["divergences"]), (1, 1, 0), report)
        self.assertEqual((len(self.posts), len(self.searches)), (2, 1))

    def test_no_grant_by_default(self):
        self.assertEqual(self.ask("deepseek", '[typeof tools.search, "search" in tools]', enabled=False),
                         ["undefined", False])
        self.assertEqual(self.searches, [])

    def test_unsupported(self):
        self.assertEqual(self.ask("xai"), {"ok": False, "error": "web search is not available for provider xai"})
        self.assertEqual(self.searches, [])

    def test_argument_errors_never_dispatch(self):
        errors = self.ask("deepseek", """
            const errors = [];
            for (const args of [{query:" "}, {query:"x",count:51}, {query:"中".repeat(129)}]) {
                try { await tools.search(args); } catch (e) { errors.push(e.message); }
            }
            errors
        """)
        self.assertEqual(self.searches, [])
        self.assertEqual(len(errors), 3)
        for message, detail in zip(errors, ["must not be empty", "between 1 and 50", "at most 128"]):
            self.assertIn(detail, message)

    def test_failures_redact_and_do_not_redirect(self):
        self.replies.extend([(307, b"moved"), (403, ("denied " + KEY).encode()),
                             (200, b"{"), (200, b"x" * (8 * 1024 * 1024 + 1))])
        errors = self.ask("deepseek", """
            const replies = [];
            for (let i=0; i<4; ++i) replies.push(await tools.search({query:String(i)}));
            replies
        """)
        self.assertEqual(len(self.searches), 4)
        self.assertEqual([r["ok"] for r in errors], [False] * 4)
        self.assertEqual([r["error"] for r in errors], [
            "HTTP 307: moved", "HTTP 403: denied [redacted]",
            "invalid search response: UnexpectedEndOfInput", "ResponseTooLarge"])
        for path in (self.root / "nib/sessions").glob("*.jsonl"):
            self.assertNotIn(KEY, path.read_text())

    def test_stream_error_redacts_credentials(self):
        self.replies.append((200, sse([{"type": "error", "message": f"{KEY} {ACCOUNT}"}])))
        self.assertEqual(self.ask("codex"), {"ok": False, "error": "[redacted] [redacted]"})


if __name__ == "__main__":
    unittest.main()
