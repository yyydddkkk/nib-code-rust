"""Offline configuration and credentials tests; no real credentials or endpoints."""
import base64
import hashlib
import json
import os
from pathlib import Path
import stat
import queue
import signal
import socket
from urllib.request import build_opener, ProxyHandler
from urllib.error import HTTPError
from urllib.parse import urlsplit, urlencode
import subprocess
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs

BIN = Path(os.environ.get("NIB_TEST_BIN", Path(__file__).resolve().parents[2] / "target/debug/nib")).resolve()


def b64(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def jwt(exp=None,account="acc-mock"):
    claims={"https://api.openai.com/auth": {"chatgpt_account_id": account, "chatgpt_plan_type": "plus"}}
    if exp is not None: claims["exp"]=exp
    return "e30."+b64(json.dumps(claims).encode())+".sig"


class ConfigAuth(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="nib-config-auth-")
        self.addCleanup(temp.cleanup)
        self.home = Path(temp.name)
        self.nib = self.home / "nib"
        self.codex = self.home / "codex"
        self.nib.mkdir()
        self.codex.mkdir()
        self.config = self.nib / "config.toml"
        self.auth = self.nib / "auth.json"
        self.env = {k: os.environ[k] for k in ("PATH","LANG","LC_ALL","SYSTEMROOT","WINDIR","TERM") if k in os.environ}
        self.env.update(HOME=str(self.home), USERPROFILE=str(self.home),
                        NIB_HOME=str(self.nib), CODEX_HOME=str(self.codex),
                        NO_PROXY="127.0.0.1")
        self.posts = []
        self.codex_requests=[]
        self.reject_codex=False
        self.reject_first_codex=False
        self.replace_on_401=None
        self.pending = 1
        self.reject_token = False
        self.reject_model = False
        self.browser_challenge = None
        self.stall_device=False
        self.device_poll_started=threading.Event()
        self.release_device_poll=threading.Event()
        parent = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                raw = self.rfile.read(int(self.headers["Content-Length"]))
                form = self.headers["Content-Type"].startswith("application/x-www-form-urlencoded")
                body = {k: v[0] for k, v in parse_qs(raw.decode()).items()} if form else json.loads(raw)
                parent.posts.append((self.path, self.headers.get("Authorization"), body))
                status = 200
                if self.path.endswith("/chat/completions"):
                    if parent.reject_model:
                        status, reply = 401, {"error": "stored-secret must never be printed"}
                    else:
                        reply = {"choices": [{"message": {"role": "assistant", "content": "mock answer"}, "finish_reason": "stop"}]}
                elif self.path=="/codex/responses":
                    parent.codex_requests.append((self.headers.get("Authorization"),self.headers.get("chatgpt-account-id")))
                    if parent.replace_on_401 is not None:
                        path,doc=parent.replace_on_401
                        path.write_text(json.dumps(doc))
                        parent.replace_on_401=None
                        status,reply=401,{"error":"synthetic-rejected-token must not leak"}
                    elif parent.reject_codex or parent.reject_first_codex:
                        parent.reject_first_codex=False
                        status,reply=401,{"error":"synthetic-rejected-token must not leak"}
                    else:
                        events=[{"type":"response.output_text.delta","delta":"mock answer"},{"type":"response.output_item.done","item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"mock answer"}]}},{"type":"response.completed","response":{"status":"completed"}}]
                        data="".join("data: "+json.dumps(e)+"\n\n" for e in events).encode()
                        self.send_response(200)
                        self.send_header("Content-Type","text/event-stream")
                        self.send_header("Content-Length",str(len(data)))
                        self.end_headers()
                        self.wfile.write(data)
                        return
                elif self.path == "/api/accounts/deviceauth/usercode":
                    reply = {"device_auth_id": "dev-1", "usercode": "ABCD-1234", "interval": "1"}
                elif self.path == "/api/accounts/deviceauth/token":
                    if parent.stall_device:
                        parent.device_poll_started.set()
                        parent.release_device_poll.wait(5)
                    if parent.pending:
                        parent.pending -= 1
                        status, reply = 403, {"error": "pending"}
                    else:
                        reply = {"authorization_code": "device-code", "code_verifier": "device-verifier"}
                elif self.path == "/oauth/token":
                    verifier = body.get("code_verifier", "")
                    valid = (verifier == "device-verifier" or
                             (body.get("code") == "browser-code" and
                              b64(hashlib.sha256(verifier.encode()).digest()) == parent.browser_challenge))
                    if body.get("grant_type")=="refresh_token" and not parent.reject_token:
                        reply={"id_token":jwt(account="acc-fresh"),"access_token":"fresh-synthetic-access","refresh_token":"fresh-synthetic-refresh"}
                    elif parent.reject_token or not valid:
                        status, reply = 400, {"error": "secret-response-must-not-leak"}
                    else:
                        reply = {"id_token": jwt(), "access_token": jwt(), "refresh_token": "issued-refresh"}
                else:
                    status, reply = 404, {}
                data = json.dumps(reply).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                try: self.wfile.write(data)
                except (BrokenPipeError, ConnectionResetError): pass

            def do_GET(self):
                self.protocol_version="HTTP/1.1"
                if self.path!="/codex/responses":
                    self.send_error(404); return
                parent.codex_requests.append((self.headers.get("Authorization"),self.headers.get("chatgpt-account-id")))
                if parent.reject_first_codex:
                    parent.reject_first_codex=False
                    self.send_response(401)
                    self.send_header("Content-Length","0")
                    self.end_headers()
                    return
                import test_provider_protocols as wire
                accept=base64.b64encode(hashlib.sha1((self.headers["Sec-WebSocket-Key"]+"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()).decode()
                self.send_response(101)
                self.send_header("Connection","Upgrade")
                self.send_header("Upgrade","websocket")
                self.send_header("Sec-WebSocket-Accept",accept)
                self.end_headers()
                self.close_connection=True
                opcode,payload=wire.receive(self.rfile)
                assert opcode==1 and json.loads(payload)["type"]=="response.create"
                for e in [{"type":"response.output_text.delta","delta":"mock answer"},{"type":"response.output_item.done","item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"mock answer"}]}},{"type":"response.completed","response":{"status":"completed"}}]:
                    self.wfile.write(wire.frame(json.dumps(e).encode()))
                self.wfile.flush()

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(lambda: (server.shutdown(), server.server_close(), thread.join()))
        self.url = f"http://127.0.0.1:{server.server_port}"

    def run_nib(self, *args, input=None, ok=True, cwd=None, **env):
        result = subprocess.run([str(BIN), *args], env={**self.env, **env},
                                cwd=cwd or self.home, input=input, capture_output=True, text=True, timeout=20)
        self.assertEqual(result.returncode == 0, ok, result)
        return result

    def resolved(self, **env):
        return json.loads(self.run_nib("config", "show", **env).stdout)

    def test_development_home_isolation(self):
        del self.env["NIB_HOME"]
        del self.env["CODEX_HOME"]
        workspace = self.home / "workspace"
        workspace.mkdir()
        zig = self.home / ".nib"
        zig_sessions = zig / "sessions"
        zig_sessions.mkdir(parents=True)
        cli = self.home / ".codex"
        cli.mkdir()
        dev = self.home / ".nib-rust"
        (zig / "config.toml").write_text('provider = "openai"\n')
        (zig / "auth.json").write_text(json.dumps({"keys": {"openai": "dummy-zig"}}))
        (zig / "AGENTS.md").write_text("Dummy Zig instructions must not appear in Rust requests.")
        (cli / "auth.json").write_text(json.dumps({"tokens": {
            "access_token": "dummy-codex", "account_id": "dummy-account"}}))
        # A valid replay record in the old home must not be discoverable by default.
        old_id = "0123456789abcdef" * 2
        (zig_sessions / (old_id + ".jsonl")).write_text(json.dumps({
            "cwd": str(workspace.resolve()), "model": "fixture", "provider": "chat_completions",
            "messages": [{"role": "system", "content": "dummy old history"}]}) + "\n")
        (zig_sessions / (old_id + ".calls.jsonl")).write_text("")
        def old_files():
            return {p: p.read_bytes() for root in (zig, cli)
                    for p in root.rglob("*") if p.is_file()}
        before = old_files()

        # Default configuration cannot see either of the two existing stores.
        cfg = self.resolved()
        self.assertEqual((cfg["provider"], cfg["credential"]), ("codex", "no key"))
        self.assertEqual(self.resolved(NIB_PROVIDER="openai")["credential"], "no key")
        self.assertFalse(dev.exists())
        self.assertEqual(self.run_nib("logout", "openai").stdout,
                         "OpenAI · nothing stored by nib\n")
        self.assertEqual(self.run_nib("logout", "codex").stdout,
                         "Codex · nothing stored by nib\n")
        self.assertFalse(dev.exists())

        # Explicit synthetic credential sources still work, independently.
        self.assertEqual(self.resolved(NIB_HOME=str(zig))["credential"], "key stored by nib")
        self.assertEqual(self.resolved(CODEX_HOME=str(cli))["credential"],
                         "ChatGPT login from the Codex CLI")
        self.assertEqual(self.resolved(OPENAI_API_KEY="dummy-env")["credential"],
                         "key from OPENAI_API_KEY")
        self.assertEqual(self.resolved(NIB_HOME=str(self.nib))["credential"], "no key")

        endpoint = dict(NIB_BASE_URL=self.url, NIB_MODEL="dev-model", NIB_API_KEY="dummy-endpoint")
        self.run_nib("ask", "--resume", old_id, "old", cwd=workspace, ok=False, **endpoint)
        self.run_nib("ask", "-c", "old", cwd=workspace, ok=False, **endpoint)
        self.run_nib("replay", old_id, "--all", "--json", ok=False)
        explicit = self.run_nib("replay", old_id, "--all", "--json", NIB_HOME=str(zig))
        self.assertEqual(json.loads(explicit.stdout)["total"], 0)
        self.assertFalse(self.posts)

        # Endpoint-only compatibility uses the same isolated session home.
        result = self.run_nib("ask", "--json", "new", cwd=workspace, **endpoint)
        events = [json.loads(line) for line in result.stdout.splitlines()]
        sid = events[0]["start"]["session_id"]
        self.assertEqual(events[-1]["end"]["text"], "mock answer")
        log = dev / "sessions" / (sid + ".jsonl")
        self.assertTrue(log.is_file())
        self.assertNotIn("Dummy Zig instructions", log.read_text())
        self.assertEqual(self.posts[-1][1], "Bearer dummy-endpoint")
        self.assertEqual(self.posts[-1][2]["model"], "dev-model")
        self.run_nib("ask", "-c", "again", cwd=workspace, **endpoint)
        self.assertEqual(list((dev / "sessions").glob("*.jsonl")), [log])
        self.assertIn("again", log.read_text())

        # Default resolved configuration and auth operations use the dev store.
        (dev / "config.toml").write_text('provider = "openai"\n')
        # API-key entry here is local synthetic storage, not an actual sign-in.
        self.assertIn("OpenAI · key stored", self.run_nib("login", "openai", input="dummy-rust\n").stdout)
        self.assertEqual(json.loads((dev / "auth.json").read_text())["keys"], {"openai": "dummy-rust"})
        self.assertEqual(self.resolved()["credential"], "key stored by nib")
        self.assertEqual(self.run_nib("logout", "openai").stdout, "OpenAI · signed out\n")
        self.assertEqual(self.resolved()["credential"], "no key")
        (dev / "sessions" / (sid + ".calls.jsonl")).write_text("")
        self.assertEqual(json.loads(self.run_nib("replay", sid, "--all", "--json").stdout)["total"], 0)
        self.assertEqual(old_files(), before)

    def test_catalogs_and_credentialed_startup(self):
        cfg = self.resolved()
        self.assertEqual((cfg["provider"], cfg["model"], cfg["context_window"]), ("codex", "gpt-6.2-sol", 500000))
        self.assertEqual(cfg["credential"], "no key")
        self.assertFalse(self.config.exists())
        self.assertFalse(self.auth.exists())
        for service, model, window, vision in [
            ("openai", "gpt-6.2-astra", 1050000, True),
            ("codex", "gpt-6.2-astra", 272000, True),
            ("anthropic", "claude-sonnet-5-5", 1000000, True),
            ("deepseek", "deepseek-v4-pro", 1000000, False),
            ("xai", "grok-4.6", 500000, True),
        ]:
            with self.subTest(service=service):
                got = self.resolved(NIB_PROVIDER=service, NIB_MODEL=model)
                self.assertEqual((got["model"], got["context_window"], got["vision"]), (model, window, vision))
        cfg = self.resolved(OPENAI_API_KEY="env-secret")
        self.assertEqual((cfg["provider"], cfg["credential"]), ("openai", "key from OPENAI_API_KEY"))
        self.assertFalse(self.config.exists())
        self.run_nib("config", "show", ok=False, NIB_PROVIDER="openai", NIB_MODEL="unknown")
        self.assertEqual(self.resolved(NIB_PROVIDER="openai", NIB_MODEL="unknown", NIB_CONTEXT_WINDOW="12345")["context_window"], 12345)
        self.resolved(NIB_TUNE="delivery=tool")
        error=self.run_nib("config","show",ok=False,NIB_TUNE="delivery=short")
        self.assertIn("NIB_TUNE: delivery has no variant 'short'; variants: user, tool",error.stderr)

    def test_codex_expiry_refreshes_selected_store_before_model_request(self):
        env=dict(NIB_PROVIDER="codex",NIB_BASE_URL=self.url,NIB_MODEL="gpt-6.2-sol",NIB_CODEX_TRANSPORT="sse",NIB_AUTH_ISSUER=self.url)
        cli=self.codex/"auth.json"
        for path in (self.auth,cli):
            with self.subTest(store=path.parent.name):
                for p in (self.auth,cli): p.unlink(missing_ok=True)
                self.posts.clear(); self.codex_requests.clear()
                expired=jwt(exp=int(time.time())-60)
                doc={"future":7,"tokens":{"id_token":jwt(),"access_token":expired,"account_id":"acc-mock","refresh_token":"old-synthetic-refresh","future_token":{"tag":1}}}
                path.write_text(json.dumps(doc)); path.chmod(0o640)
                result=self.run_nib("ask","--json","refresh",**env)
                events=[json.loads(line) for line in result.stdout.splitlines()]
                self.assertEqual(events[-1]["end"]["text"],"mock answer")
                self.assertFalse(any("retry" in e for e in events))
                self.assertEqual([p[0] for p in self.posts],["/oauth/token","/codex/responses"])
                self.assertEqual(self.posts[0][2]["grant_type"],"refresh_token")
                self.assertEqual(self.posts[0][2]["refresh_token"],"old-synthetic-refresh")
                self.assertEqual(self.codex_requests,[("Bearer fresh-synthetic-access","acc-fresh")])
                fresh=json.loads(path.read_text())
                self.assertEqual(fresh["future"],7)
                self.assertEqual(fresh["tokens"]["future_token"],{"tag":1})
                self.assertEqual(fresh["tokens"]["refresh_token"],"fresh-synthetic-refresh")
                self.assertEqual(fresh["tokens"]["access_token"],"fresh-synthetic-access")
                self.assertRegex(fresh["last_refresh"],r"^\d{4}-\d{2}-\d{2}T")
                self.assertFalse((cli if path==self.auth else self.auth).exists())
                if os.name=="posix": self.assertEqual(stat.S_IMODE(path.stat().st_mode),0o600 if path==self.auth else 0o640)
                self.assertNotIn(expired,result.stdout+result.stderr)
                self.assertNotIn("fresh-synthetic-access",result.stdout+result.stderr)

    def test_codex_401_rereads_replacement_and_limits_rejected_credentials(self):
        env=dict(NIB_PROVIDER="codex",NIB_BASE_URL=self.url,NIB_MODEL="gpt-6.2-sol",NIB_CODEX_TRANSPORT="sse",NIB_AUTH_ISSUER=self.url)
        self.auth.write_text(json.dumps({"tokens":{"access_token":"synthetic-rejected-token","account_id":"old-account"}}))
        replacement={"tokens":{"access_token":"synthetic-new-token","account_id":"new-account"},"concurrent":7}
        self.replace_on_401=(self.auth,replacement)
        result=self.run_nib("ask","--json","reread",**env)
        events=[json.loads(line) for line in result.stdout.splitlines()]
        self.assertEqual(events[-1]["end"]["steps"],1)
        self.assertEqual(self.codex_requests,[("Bearer synthetic-rejected-token","old-account"),("Bearer synthetic-new-token","new-account")])
        self.assertEqual([p[0] for p in self.posts],["/codex/responses"]*2)
        self.assertEqual(json.loads(self.auth.read_text()),replacement)
        self.assertFalse(any("retry" in e for e in events))
        self.posts.clear(); self.codex_requests.clear(); self.reject_codex=True
        error=self.run_nib("ask","--json","rejected",ok=False,**env)
        events=[json.loads(line) for line in error.stdout.splitlines()]
        self.assertEqual(len(self.codex_requests),2)
        self.assertFalse(any("retry" in e for e in events))
        self.assertIn("run nib login codex",events[-1]["error"]["message"])
        for secret in ("synthetic-rejected-token","synthetic-new-token","must not leak"):
            self.assertNotIn(secret,error.stdout+error.stderr)

    def test_codex_401_refreshes_dated_token_in_same_attempt_on_sse_and_websocket(self):
        for transport in ("sse","websocket"):
            with self.subTest(transport=transport):
                self.posts.clear(); self.codex_requests.clear(); self.reject_first_codex=True
                access=jwt(exp=int(time.time())+3600)
                self.auth.write_text(json.dumps({"tokens":{"access_token":access,"id_token":jwt(),"account_id":"acc-mock","refresh_token":"old-synthetic-refresh"}}))
                result=self.run_nib("ask","--json","rejected dated token",NIB_PROVIDER="codex",NIB_BASE_URL=self.url,NIB_MODEL="gpt-6.2-sol",NIB_CODEX_TRANSPORT=transport,NIB_AUTH_ISSUER=self.url)
                events=[json.loads(line) for line in result.stdout.splitlines()]
                self.assertEqual(events[-1]["end"]["steps"],1)
                self.assertFalse(any("retry" in e for e in events))
                self.assertEqual(self.codex_requests,[(f"Bearer {access}","acc-mock"),("Bearer fresh-synthetic-access","acc-fresh")])
                refreshes=[p for p in self.posts if p[0]=="/oauth/token"]
                self.assertEqual(len(refreshes),1)
                self.assertEqual(refreshes[0][2]["refresh_token"],"old-synthetic-refresh")
                self.assertNotIn(access,result.stdout+result.stderr)
                self.assertNotIn("fresh-synthetic-access",result.stdout+result.stderr)

    def test_codex_missing_and_invalid_credentials_fail_without_request(self):
        for contents in (None,'not-json-synthetic-secret',json.dumps({"tokens":{"access_token":"fake-invalid-secret"}})):
            path=self.codex/"auth.json"
            path.unlink(missing_ok=True)
            if contents is not None:path.write_text(contents)
            error=self.run_nib("ask","--json","missing credentials",ok=False,NIB_PROVIDER="codex",NIB_BASE_URL=self.url,NIB_MODEL="gpt-6.2-sol",NIB_CODEX_TRANSPORT="sse",NIB_AUTH_ISSUER=self.url)
            combined=error.stdout+error.stderr
            self.assertIn("codex",combined.lower())
            self.assertIn("login",combined.lower())
            self.assertNotIn("fake-invalid-secret",combined)
            self.assertNotIn("not-json-synthetic-secret",combined)
            self.assertEqual(self.posts,[])
            self.assertEqual(self.codex_requests,[])

    def test_codex_refresh_failure_preserves_old_store_and_redacts_diagnostic(self):
        self.reject_token=True
        access=jwt(exp=int(time.time())-60)
        self.auth.write_text(json.dumps({"tokens":{"access_token":access,"id_token":jwt(),"account_id":"acc-mock","refresh_token":"old-synthetic-refresh"}}))
        before=self.auth.read_bytes()
        error=self.run_nib("ask","--json","refresh failure",ok=False,NIB_PROVIDER="codex",NIB_BASE_URL=self.url,NIB_MODEL="gpt-6.2-sol",NIB_CODEX_TRANSPORT="sse",NIB_AUTH_ISSUER=self.url)
        self.assertEqual([post[0] for post in self.posts],["/oauth/token"])
        self.assertEqual(self.codex_requests,[])
        self.assertEqual(self.auth.read_bytes(),before)
        self.assertIn("could not be refreshed",error.stdout+error.stderr)
        for secret in (access,"old-synthetic-refresh","secret-response-must-not-leak"):
            self.assertNotIn(secret,error.stdout+error.stderr)

    def test_effort_precedence_and_limits(self):
        self.config.write_text(f'''provider = "chat_completions"
effort = "medium"
[chat_completions]
model = "file-model"
base_url = "{self.url}"
context_window = 100000
[limits]
llm_concurrency = 2
llm_calls_per_run = 3
llm_input_kib = 17
agent_concurrency = 2
max_steps = 5
run_output_bytes = 32768
stream_idle_timeout_s = 20
stream_content_timeout_s = 15
request_timeout_s = 30
''')
        self.env["NIB_API_KEY"] = "test-only"
        cfg = self.resolved(NIB_MODEL="env-model", NIB_CONTEXT_WINDOW="12345",
                            NIB_RUN_OUTPUT_BYTES="16384", NIB_REQUEST_TIMEOUT_S="7")
        self.assertEqual(cfg["context_window"], 12345)
        self.assertEqual(cfg["model"], "env-model")
        self.assertEqual(cfg["reasoning"], {"thinking": True, "effort": "medium"})
        limits = cfg["limits"]
        self.assertEqual([limits[k] for k in ("llm_concurrency", "llm_calls_per_run", "llm_input_kib",
                                               "agent_concurrency", "max_steps", "run_output_bytes",
                                               "stream_idle_timeout_s", "stream_content_timeout_s", "request_timeout_s")],
                         [2, 3, 17, 2, 5, 16384, 20, 15, 7])
        # The pinned tri-state is preserved on both resolved config and wire.
        self.assertEqual(self.resolved(NIB_REASONING_EFFORT="high")["reasoning"],
                         {"thinking": None, "effort": "high"})
        cases = [
            ({}, [], "medium", {"type": "enabled"}),
            ({"NIB_REASONING_EFFORT": "high"}, [], "high", None),
            ({"NIB_THINKING": "off", "NIB_REASONING_EFFORT": "max"}, [], None, {"type": "disabled"}),
            ({"NIB_THINKING": "on"}, [], None, {"type": "enabled"}),
            ({"NIB_REASONING_EFFORT": "high"}, ["--effort", "default"], None, None),
            ({"NIB_THINKING": "off"}, ["--effort", "low"], "low", {"type": "enabled"}),
        ]
        for env, args, effort, thinking in cases:
            result = self.run_nib("ask", "--json", *args, "hello", **env)
            self.assertIn("mock answer", result.stdout)
            _, auth, body = self.posts[-1]
            self.assertEqual(auth, "Bearer test-only")
            self.assertEqual(body["model"], "file-model")
            self.assertEqual(body.get("reasoning_effort"), effort)
            self.assertEqual(body.get("thinking"), thinking)
        for env in [{"NIB_CONTEXT_WINDOW": "0"}, {"NIB_RUN_OUTPUT_BYTES": "16383"},
                    {"NIB_REASONING_EFFORT": "invalid"}, {"NIB_REQUEST_TIMEOUT_S": "0"}]:
            self.run_nib("config", "show", ok=False, **env)
        self.config.write_text("[limits]\nllm_concurrency = 0\n")
        self.run_nib("config", "show", ok=False)

    def test_config_diagnostics_report_actual_source_line_and_do_not_echo_secrets(self):
        self.config.write_text('[codex]\naccess_token = "synthetic-forbidden-value"\n')
        error=self.run_nib("config","show",ok=False)
        self.assertIn(f"{self.config}:2:",error.stderr)
        self.assertIn("use NIB_API_KEY",error.stderr)
        self.assertNotIn("synthetic-forbidden-value",error.stderr+error.stdout)
        self.config.write_bytes(b"# comment\n# \xff")
        error=self.run_nib("config","show",ok=False)
        self.assertIn(f"{self.config}:2: invalid UTF-8",error.stderr)

    def test_custom_chat_effort_and_api_key_precedence(self):
        self.config.write_text(f'''provider = "local"
[providers.local]
protocol = "chat_completions"
base_url = "{self.url}"
model = "local-model"
context_window = 32768
vision = true
max_output = 4096
api_key_env = "LOCAL_API_KEY"
''')
        self.auth.write_text(json.dumps({"keys": {"local": "stored-secret"}, "future": 7}))
        cfg = self.resolved(LOCAL_API_KEY="env-secret")
        self.assertEqual((cfg["credential"], cfg["vision"], cfg["max_output"]), ("key from LOCAL_API_KEY", True, 4096))
        self.run_nib("ask", "--effort", "high", "hello", LOCAL_API_KEY="env-secret")
        _, auth, body = self.posts[-1]
        self.assertEqual(auth, "Bearer env-secret")
        self.assertEqual(body["reasoning_effort"], "high")
        self.assertNotIn("thinking", body)
        self.run_nib("ask", "--effort", "off", "hello")
        _, auth, body = self.posts[-1]
        self.assertEqual(auth, "Bearer stored-secret")
        self.assertEqual(body["reasoning_effort"], "none")
        self.assertNotIn("thinking", body)
        self.reject_model = True
        denied = self.run_nib("ask", "hello", ok=False)
        self.assertIn("the key stored by nib", denied.stderr)
        self.assertNotIn("stored-secret", denied.stderr + denied.stdout)
        self.assertNotIn("must never be printed", denied.stderr + denied.stdout)
        denied = self.run_nib("ask", "hello", ok=False, LOCAL_API_KEY="env-secret")
        self.assertIn("LOCAL_API_KEY", denied.stderr)
        self.assertNotIn("env-secret", denied.stderr + denied.stdout)
        self.reject_model = False
        result = self.run_nib("logout", "local", LOCAL_API_KEY="env-secret")
        self.assertEqual(result.stdout, "local · signed out · key still set in LOCAL_API_KEY\n")
        self.assertEqual(json.loads(self.auth.read_text()), {"keys": {}, "future": 7})
        self.config.write_text(self.config.read_text().replace('api_key_env = "LOCAL_API_KEY"\n', ""))
        self.assertEqual(self.resolved()["credential"], "no key needed")
        self.run_nib("ask", "hello")
        self.assertIsNone(self.posts[-1][1])

    def test_cli_login_logout_and_redacted_errors(self):
        listing = self.run_nib("login", input="", ok=False)
        self.assertIn("Codex", listing.stdout)
        self.assertIn("xAI", listing.stdout)
        done = self.run_nib("login", "anthropic", input="fake-cli-key\n")
        self.assertTrue(done.stdout.endswith("Anthropic · key stored\n"))
        self.assertNotIn("fake-cli-key", done.stdout + done.stderr)
        self.assertEqual(json.loads(self.auth.read_text()), {"keys": {"anthropic": "fake-cli-key"}})
        if os.name == "posix":
            self.assertEqual(stat.S_IMODE(self.auth.stat().st_mode), 0o600)
        numbered = self.run_nib("login", input="5\nfake-xai\n")
        self.assertIn("xAI · key stored", numbered.stdout)
        self.assertEqual(json.loads(self.auth.read_text())["keys"]["xai"], "fake-xai")
        self.run_nib("login", "nope", input="", ok=False)
        self.run_nib("login", "openai", input="\n", ok=False)
        out = self.run_nib("logout", "anthropic", ANTHROPIC_API_KEY="from-env")
        self.assertEqual(out.stdout, "Anthropic · signed out · key still set in ANTHROPIC_API_KEY\n")
        self.assertEqual(self.run_nib("logout", "anthropic").stdout, "Anthropic · nothing stored by nib\n")
        self.assertIn("nib login [service]", self.run_nib("--help").stdout)
        self.assertIn("nib logout <service>", self.run_nib("--help").stdout)
        original = self.auth.read_bytes()
        self.config.write_text('api_key = "config-secret"\n')
        error = self.run_nib("login", "openai", input="new-key\n", ok=False)
        self.assertNotIn("config-secret", error.stdout + error.stderr)
        self.assertEqual(self.auth.read_bytes(), original)
        self.config.unlink()
        self.auth.write_text('["malformed-secret"]')
        error = self.run_nib("login", "openai", input="new-key\n", ok=False)
        self.assertNotIn("malformed-secret", error.stdout + error.stderr)
        self.assertEqual(self.auth.read_text(), '["malformed-secret"]')

    def test_codex_device_login_and_cli_fallback(self):
        cli = self.codex / "auth.json"
        cli.write_text(json.dumps({"tokens": {"access_token": "cli-test-token", "account_id": "cli-account"}}))
        original = cli.read_bytes()
        self.assertEqual(self.resolved()["credential"], "ChatGPT login from the Codex CLI")
        result = self.run_nib("login", "codex", "--device", NIB_AUTH_ISSUER=self.url)
        self.assertIn(f"Open {self.url}/codex/device\nEnter code ABCD-1234\n", result.stdout)
        self.assertTrue(result.stdout.endswith("Codex · signed in · ChatGPT Plus\n"))
        tokens = json.loads(self.auth.read_text())["tokens"]
        self.assertEqual(tokens["account_id"], "acc-mock")
        self.assertEqual(tokens["refresh_token"], "issued-refresh")
        self.assertNotIn(tokens["access_token"], result.stdout + result.stderr)
        self.assertEqual([post[0] for post in self.posts],
                         ["/api/accounts/deviceauth/usercode", "/api/accounts/deviceauth/token",
                          "/api/accounts/deviceauth/token", "/oauth/token"])
        self.assertEqual(self.posts[-1][2]["redirect_uri"], self.url + "/deviceauth/callback")
        self.assertEqual(self.posts[-1][2]["client_id"], "app_EMoamEEZ73f0CkXaXp7hrann")
        self.assertEqual(self.resolved()["credential"], "ChatGPT login stored by nib")
        self.assertEqual(self.run_nib("logout", "codex").stdout, "Codex · signed out · Codex CLI login kept\n")
        self.assertEqual(cli.read_bytes(), original)
        self.assertNotIn("tokens", json.loads(self.auth.read_text()))
        self.reject_token = True
        original = self.auth.read_bytes()
        error = self.run_nib("login", "codex", "--device", NIB_AUTH_ISSUER=self.url, ok=False)
        self.assertNotIn("secret-response-must-not-leak", error.stdout + error.stderr)
        self.assertEqual(self.auth.read_bytes(), original)
        self.run_nib("login", "codex", "--device", NIB_AUTH_ISSUER="https://example.test", ok=False)


    def test_codex_browser_callback_and_cancellation(self):
        def start():
            process = subprocess.Popen([str(BIN), "login", "codex"], env={**self.env,
                "NIB_AUTH_ISSUER": self.url, "NIB_AUTH_PORT": "0"}, cwd=self.home,
                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            def cleanup():
                if process.poll() is None:
                    process.kill()
                process.communicate(timeout=5)
            self.addCleanup(cleanup)
            lines = queue.Queue()
            def read_prompt():
                for _ in range(2):
                    lines.put(process.stdout.readline())
            reader = threading.Thread(target=read_prompt, daemon=True)
            reader.start()
            self.assertIn("Waiting for ChatGPT sign-in", lines.get(timeout=5))
            url = lines.get(timeout=5).strip().removeprefix("Open ")
            reader.join(timeout=5)
            params = {k: v[0] for k, v in parse_qs(urlsplit(url).query).items()}
            self.assertEqual(params["code_challenge_method"], "S256")
            self.assertEqual(params["response_type"], "code")
            self.assertEqual(params["originator"], "nib")
            self.assertEqual(len(params["state"]), 43)
            self.assertEqual(len(params["code_challenge"]), 43)
            return process, params
        process, params = start()
        self.browser_challenge = params["code_challenge"]
        client = build_opener(ProxyHandler({}))
        redirect = params["redirect_uri"]
        with self.assertRaises(HTTPError) as error:
            client.open(redirect + "?code=browser-code&state=wrong", timeout=3)
        self.assertEqual(error.exception.code, 400)
        error.exception.close()
        self.assertFalse(self.auth.exists())
        self.assertFalse(self.posts)
        with client.open(redirect + "?" + urlencode({"code": "browser-code", "state": params["state"]}), timeout=5) as response:
            self.assertEqual(response.status, 200)
            self.assertIn(b"Signed in", response.read())
        stdout, stderr = process.communicate(timeout=5)
        self.assertEqual(process.returncode, 0, stderr)
        self.assertIn("Codex · signed in · ChatGPT Plus", stdout)
        self.assertEqual(self.posts[-1][2]["redirect_uri"], redirect)
        tokens = json.loads(self.auth.read_text())["tokens"]
        self.assertEqual(tokens["account_id"], "acc-mock")
        self.assertNotIn(tokens["access_token"], stdout + stderr)
        self.auth.unlink()
        if os.name == "posix":
            process, params = start()
            process.send_signal(signal.SIGINT)
            stdout, stderr = process.communicate(timeout=5)
            self.assertNotEqual(process.returncode, 0)
            self.assertIn("Sign-in canceled", stderr)
            self.assertFalse(self.auth.exists())

    def test_codex_busy_browser_port_falls_back_to_device_login(self):
        with socket.socket() as occupied:
            occupied.bind(("127.0.0.1",0)); occupied.listen(1)
            result=self.run_nib("login","codex",NIB_AUTH_ISSUER=self.url,NIB_AUTH_PORT=str(occupied.getsockname()[1]))
        self.assertIn("Enter code ABCD-1234",result.stdout)
        self.assertIn("signed in",result.stdout)
        self.assertEqual(json.loads(self.auth.read_text())["tokens"]["account_id"],"acc-mock")

    @unittest.skipUnless(os.name=="posix","POSIX signal fixture")
    def test_codex_device_network_wait_cancels_without_saving(self):
        self.stall_device=True
        process=subprocess.Popen([str(BIN),"login","codex","--device"],env={**self.env,"NIB_AUTH_ISSUER":self.url},cwd=self.home,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
        try:
            self.assertTrue(self.device_poll_started.wait(5))
            start=time.monotonic()
            process.send_signal(signal.SIGINT)
            stdout,stderr=process.communicate(timeout=2)
            self.assertLess(time.monotonic()-start,2)
            self.assertNotEqual(process.returncode,0)
            self.assertIn("Sign-in canceled",stderr)
            self.assertFalse(self.auth.exists())
        finally:
            self.release_device_poll.set()
            if process.poll() is None:process.kill();process.communicate()


if __name__ == "__main__":
    unittest.main()
