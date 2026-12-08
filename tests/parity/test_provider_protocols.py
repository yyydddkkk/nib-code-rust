"""Offline Responses, Anthropic and Codex wire contract tests.

Based on pinned tests/test_providers.py, test_codex.py and
test_codex_websocket.py. All keys, opaque continuations and server IDs are
synthetic; Run fixtures evaluate pure arithmetic only.
Includes durable multi-protocol resume with synthetic stored credentials.
Real login/refresh, child inheritance, images and TUI remain outside this gate.
"""
import base64
import hashlib
import http.server
import json
import os
from pathlib import Path
import signal
import struct
import subprocess
import sys
import tempfile
import threading
import time
import traceback
import unittest

BIN = Path(os.environ.get("NIB_TEST_BIN", Path(__file__).resolve().parents[2] / "target/debug/nib")).resolve()
KEY = "synthetic-provider-key"
ACCOUNT = "synthetic-account"
CODE = "6 * 7"
ARGS = json.dumps({"code": CODE})


def event(kind, **kw):
    return dict(type=kind, **kw)


def responses(tool, custom=False):
    reasoning = dict(type="reasoning", id="rs_1", summary=[], encrypted_content="opaque-response")
    message = dict(type="message", role="assistant", phase="commentary" if tool else "final_answer",
                   content=[dict(type="output_text", text="working" if tool else "mock answer")])
    items = [reasoning, message]
    if tool:
        items.append(dict(type="custom_tool_call" if custom else "function_call", call_id="call_1", name="run",
                          **({"input": CODE} if custom else {"arguments": ARGS})))
    result = [event("response.created", response={"id": "r1", "status": "in_progress"})]
    for i, item in enumerate(items):
        result.append(event("response.output_item.added", output_index=i, item=item))
        if item is message:
            result.append(event("response.output_text.delta", output_index=i, delta=item["content"][0]["text"]))
        if i == 2:
            kind = "response.custom_tool_call_input.delta" if custom else "response.function_call_arguments.delta"
            args = CODE if custom else ARGS
            result.extend(event(kind, output_index=i, delta=part) for part in (args[:3], args[3:]))
        result.append(event("response.output_item.done", output_index=i, item=item))
    result.append(event("response.completed", response=dict(id="r1" if tool else "r2", status="completed",
                        usage=dict(input_tokens=100, output_tokens=10, input_tokens_details=dict(cached_tokens=8, cache_write_tokens=4)))))
    return result


def messages(tool):
    result = [event("message_start", message=dict(usage=dict(input_tokens=88, output_tokens=1,
                     cache_read_input_tokens=8, cache_creation_input_tokens=4)))]
    blocks = [dict(type="thinking", thinking="", signature=""), dict(type="redacted_thinking", data="opaque-redacted"),
              dict(type="tool_use", id="call_1", name="run", input={})] if tool else [dict(type="text", text="")]
    for i, block in enumerate(blocks):
        result.append(event("content_block_start", index=i, content_block=block))
        if block["type"] == "thinking":
            result.append(event("content_block_delta", index=i, delta=dict(type="thinking_delta", thinking="reason")))
            for part in ("opaque-", "signature"):
                result.append(event("content_block_delta", index=i, delta=dict(type="signature_delta", signature=part)))
        elif block["type"] == "tool_use":
            for part in (ARGS[:9], ARGS[9:]):
                result.append(event("content_block_delta", index=i, delta=dict(type="input_json_delta", partial_json=part)))
        elif block["type"] == "text":
            result.append(event("content_block_delta", index=i, delta=dict(type="text_delta", text="mock answer")))
        result.append(event("content_block_stop", index=i))
    result.extend([event("message_delta", delta=dict(stop_reason="tool_use" if tool else "end_turn"), usage=dict(output_tokens=10)),
                   event("message_stop")])
    return result


def frame(payload, opcode=1, fin=True):
    length = len(payload)
    header = bytes([(0x80 if fin else 0) | opcode])
    if length < 126:
        return header + bytes([length]) + payload
    if length <= 65535:
        return header + b"\x7e" + struct.pack("!H", length) + payload
    return header + b"\x7f" + struct.pack("!Q", length) + payload


def receive(reader):
    head = reader.read(2)
    if not head:
        return None, None
    assert len(head) == 2 and head[0] & 0x80 and head[1] & 0x80, head
    length = head[1] & 127
    if length == 126:
        length = struct.unpack("!H", reader.read(2))[0]
    elif length == 127:
        length = struct.unpack("!Q", reader.read(8))[0]
    mask = reader.read(4)
    payload = reader.read(length)
    assert len(payload) == length
    return head[0] & 15, bytes(b ^ mask[i % 4] for i, b in enumerate(payload))


class Mock(http.server.ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, provider, mode="normal", custom=False):
        self.provider, self.mode, self.custom = provider, mode, custom
        self.posts, self.handshakes, self.frames, self.errors = [], [], [], []
        self.pongs = 0
        self.stopping = threading.Event()
        self.stall_started = threading.Event()
        self.socket_closed = threading.Event()
        super().__init__(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.serve_forever, kwargs={"poll_interval": .02}, daemon=True)
        self.thread.start()

    def handle_error(self, *_):
        # The client intentionally tears down failed HTTP connections. The
        # HTTP/1.1 handler may already be waiting for its next request.
        if isinstance(sys.exc_info()[1], (BrokenPipeError, ConnectionResetError)):
            return
        self.errors.append(traceback.format_exc())

    def close(self):
        self.stopping.set()
        self.shutdown()
        self.server_close()
        self.thread.join(timeout=3)


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def send_status(self, status):
        body = KEY.encode() if status == 401 else b""
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        try:
            mock = self.server
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            mock.posts.append((self.path, dict(self.headers), body))
            if mock.mode == "unauthorized":
                return self.send_status(401)
            if mock.mode == "http-retry" and len(mock.posts) == 1:
                return self.send_status(503)
            if mock.provider == "anthropic":
                tool = not any(b["type"] == "tool_result" for m in body["messages"] for b in m["content"])
                events = messages(tool)
            else:
                tool = not any(m.get("type", "").endswith("_call_output") for m in body["input"])
                events = responses(tool, mock.custom)
            if mock.mode in ("byte-stall", "content-stall"):
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Transfer-Encoding", "chunked")
                self.end_headers()
                first = (("data: " + json.dumps(event("response.output_text.delta", delta="visible")) + "\n\n").encode())
                self.wfile.write(b"%x\r\n" % len(first) + first + b"\r\n")
                self.wfile.flush()
                while not mock.stopping.wait(.1):
                    if mock.mode == "content-stall":
                        self.wfile.write(b"8\r\n: ping\n\n\r\n")
                        self.wfile.flush()
                return
            if mock.mode == "partial":
                events = events[:-1]
            if mock.mode == "malformed-completion":
                if mock.provider == "anthropic":
                    events[-2]["delta"]["stop_reason"] = 42
                else:
                    events[-1]["response"]["status"] = 42
            if mock.mode == "oversized-event":
                events = [event("ping", padding="x" * (2 * 1024 * 1024))]

            if mock.mode == "fatal":
                events = [event("response.failed", response=dict(error=dict(code="invalid_prompt", message="invalid prompt")))]
            if mock.mode == "codex-retry" and len(mock.posts) == 1:
                events = [event("response.output_text.delta", delta="failed partial"),
                          event("response.failed", response=dict(error=dict(code="server_error", message="retry later")))]
            if mock.mode == "codex-retry" and len(mock.posts) == 2:
                events = responses(False, mock.custom)
            if mock.mode == "partial-tool":
                events = [event("response.function_call_arguments.delta", output_index=0, delta=ARGS[:3]),
                          event("response.completed", response=dict(status="completed"))]
            if mock.mode in ("fallback", "bad-accept", "frame-error", "fallback-visible", "http-retry"):
                # For fallback/retry exercise one complete text answer.
                events = responses(False, mock.custom)
            payload = b"".join(("data: " + json.dumps(e) + "\n\n").encode() for e in events)
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass

    def do_GET(self):
        mock = self.server
        mock.handshakes.append((self.path, dict(self.headers)))
        if mock.mode == "fallback":
            return self.send_status(426)
        accept = base64.b64encode(hashlib.sha1((self.headers["Sec-WebSocket-Key"] +
                                "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()).decode()
        self.send_response(101)
        self.send_header("Connection", "Upgrade")
        self.send_header("Upgrade", "websocket")
        self.send_header("Sec-WebSocket-Accept", "invalid" if mock.mode == "bad-accept" else accept)
        self.send_header("x-codex-turn-state", "mock-turn")
        self.end_headers()
        self.close_connection = True
        if mock.mode == "bad-accept":
            return
        try:
            while not mock.stopping.is_set():
                opcode, payload = receive(self.rfile)
                if opcode is None or opcode == 8:
                    return
                if opcode == 10:
                    assert payload == b"ping"
                    mock.pongs += 1
                    continue
                assert opcode == 1
                body = json.loads(payload)
                mock.frames.append(body)
                count = len(mock.frames)
                if mock.mode == "stall":
                    mock.stall_started.set()
                    self.connection.settimeout(5)
                    if self.rfile.read(1) == b"":
                        mock.socket_closed.set()
                    return
                if mock.mode in ("frame-error", "fallback-visible"):
                    if mock.mode == "fallback-visible":
                        self.wfile.write(frame(json.dumps(event("response.output_text.delta", delta="failed partial")).encode()))
                    self.wfile.write(frame(b"invalid binary", opcode=2))
                    self.wfile.flush()
                    return
                if mock.mode == "stale" and count == 1:
                    events = responses(True, True)
                elif mock.mode == "previous-missing" and count == 2:
                    events = [event("error", code="previous_response_not_found", message="missing cache")]
                else:
                    events = responses(count == 1, True)
                self.wfile.write(frame(b"ping", opcode=9))
                for e in events:
                    data = json.dumps(e).encode()
                    # Fragmented text plus ping/pong handling, like the reference.
                    self.wfile.write(frame(data[:3], fin=False) + frame(data[3:], opcode=0))
                self.wfile.flush()
                if mock.mode == "stale" and count == 1:
                    self.wfile.write(frame(b"\x03\xe8", opcode=8))
                    self.wfile.flush()
                    return
        except (BrokenPipeError, ConnectionResetError):
            pass


class Protocols(unittest.TestCase):
    def setup_mock(self, provider, mode, custom, transport, model):
        mock = Mock(provider, mode, custom)
        self.addCleanup(mock.close)
        directory = tempfile.TemporaryDirectory(prefix="nib-protocol-")
        self.addCleanup(directory.cleanup)
        env = {k: v for k,v in os.environ.items() if not k.startswith(("NIB_", "OPENAI_", "CODEX_", "ANTHROPIC_", "DEEPSEEK_", "XAI_"))}
        env.update(HOME=directory.name, NIB_HOME=directory.name, CODEX_HOME=directory.name,
                   NIB_PROVIDER=provider, NIB_API_KEY=KEY, OPENAI_API_KEY=KEY,
                   ANTHROPIC_API_KEY=KEY, XAI_API_KEY=KEY, NIB_CONTEXT_WINDOW="128000",
                   NIB_BASE_URL=f"http://127.0.0.1:{mock.server_port}", NIB_CODEX_TRANSPORT=transport,
                   NIB_CODEX_RUN_TOOL="custom" if custom else "function",
                   NIB_MODEL=model or ("claude-sonnet-5-5" if provider == "anthropic" else "gpt-6.2-sol"))
        if provider == "codex":
            (Path(directory.name) / "auth.json").write_text(json.dumps({"tokens": {"access_token": KEY, "account_id": ACCOUNT, "refresh_token": "synthetic-refresh"}}))
        return mock, directory.name, env

    def execute(self, provider, *, mode="normal", custom=False, transport="sse", effort="high", model=None, ok=True, overrides=None):
        mock, cwd, env = self.setup_mock(provider, mode, custom, transport, model)
        env.update(overrides or {})
        result = subprocess.run([str(BIN),"ask","--json","--effort",effort,"round trip"], env=env,
                                cwd=cwd, capture_output=True, text=True, timeout=35)
        self.assertEqual(result.returncode == 0, ok, result.stdout + result.stderr)
        self.assertFalse(mock.errors, mock.errors)
        self.assertNotIn(KEY, result.stdout + result.stderr)
        self.assertNotIn("opaque-response", result.stdout + result.stderr)
        self.assertNotIn("opaque-signature", result.stdout + result.stderr)
        return mock, [json.loads(line) for line in result.stdout.splitlines()]

    def assert_round_trip(self, events):
        self.assertEqual([e["run_start"] for e in events if "run_start" in e], [CODE])
        self.assertTrue(next(e["run_end"] for e in events if "run_end" in e)["ok"])
        self.assertIn("42", next(e["run_end"]["output"] for e in events if "run_end" in e))
        end = events[-1]["end"]
        self.assertEqual(end["text"], "mock answer")
        self.assertEqual(end["steps"], 2)
        self.assertEqual(end["usage"], dict(prompt_tokens=200, completion_tokens=20,
                                           prompt_cache_hit_tokens=16, prompt_cache_write_tokens=8))

    def test_responses_round_trip(self):
        for provider,custom in (("openai",True),("xai",False),("codex",True),("codex",False)):
            with self.subTest(provider=provider,custom=custom):
                mock, events = self.execute(provider,custom=custom)
                self.assert_round_trip(events)
                self.assertEqual(len(mock.posts),2)
                for path, headers, body in mock.posts:
                    headers = {k.lower():v for k,v in headers.items()}
                    self.assertEqual(path,"/codex/responses" if provider == "codex" else "/responses")
                    self.assertEqual(headers["authorization"],f"Bearer {KEY}")
                    self.assertEqual(headers.get("chatgpt-account-id"),ACCOUNT if provider == "codex" else None)
                    self.assertEqual(body["tools"][0]["type"],"custom" if custom else "function")
                    self.assertEqual(body["reasoning"],{"effort":"high"})
                    self.assertFalse(body["store"])
                    self.assertEqual(body["include"],["reasoning.encrypted_content"])
                    if provider != "xai":
                        self.assertEqual(body["input"][0]["role"], "developer")
                history = mock.posts[-1][2]["input"]
                self.assertEqual(next(m["encrypted_content"] for m in history if m.get("type") == "reasoning"),"opaque-response")
                self.assertEqual(next(m["phase"] for m in history if m.get("role") == "assistant"),"commentary")
                self.assertEqual(history[-1]["type"],"custom_tool_call_output" if custom else "function_call_output")
                self.assertEqual(history[-1]["call_id"],"call_1")
                self.assertIn("42",history[-1]["output"])

    def test_anthropic_signed_continuation_and_usage(self):
        mock, events = self.execute("anthropic")
        self.assert_round_trip(events)
        self.assertEqual(len(mock.posts),2)
        for path, headers, body in mock.posts:
            headers = {k.lower():v for k,v in headers.items()}
            self.assertEqual(path,"/v1/messages")
            self.assertEqual(headers["x-api-key"],KEY)
            self.assertEqual(headers["anthropic-version"],"2023-06-01")
            self.assertNotIn("authorization",headers)
            self.assertEqual(body["system"][-1]["cache_control"],{"type":"ephemeral"})
            self.assertEqual(body["tools"][-1]["cache_control"],{"type":"ephemeral"})
            self.assertEqual(body["thinking"]["type"],"adaptive")
            self.assertEqual(body["output_config"],{"effort":"low"})
            self.assertEqual(body["messages"][-1]["output_config"],{"effort":"high"})
        history = mock.posts[-1][2]["messages"]
        blocks = next(m["content"] for m in history if m["role"] == "assistant")
        self.assertEqual([b["type"] for b in blocks],["thinking","redacted_thinking","tool_use"])
        self.assertEqual(blocks[0]["signature"],"opaque-signature")
        self.assertEqual(blocks[1]["data"],"opaque-redacted")
        self.assertEqual(blocks[2]["input"],{"code":CODE})
        result = [m for m in history if m["role"]=="user"][-1]["content"][-1]
        self.assertEqual(result["tool_use_id"],"call_1")
        self.assertEqual(result["cache_control"],{"type":"ephemeral"})

    def test_durable_resume_resolves_persisted_service_and_model(self):
        for provider, custom in (("openai", True), ("anthropic", False), ("codex", True)):
            with self.subTest(provider=provider):
                mock, cwd, env = self.setup_mock(provider, "normal", custom, "sse", None)
                home = Path(cwd)
                env["CODEX_HOME"] = str(home / "codex-home")
                original_model = env["NIB_MODEL"]
                # Both initial and resumed requests resolve to the mock. The
                # selected service's endpoint must NOT be inherited on resume.
                (home / "config.toml").write_text(
                    f'[{provider}]\nbase_url = "{env["NIB_BASE_URL"]}"\n')
                if provider != "codex":
                    (home / "auth.json").write_text(json.dumps({"keys": {provider: KEY}}))
                    env.pop("OPENAI_API_KEY")
                    env.pop("ANTHROPIC_API_KEY")

                def ask(*args):
                    result = subprocess.run([str(BIN), "ask", "--json", *args], env=env,
                                            cwd=cwd, capture_output=True, text=True, timeout=20)
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    for secret in (KEY, "opaque-response", "opaque-signature", "opaque-redacted"):
                        self.assertNotIn(secret, result.stdout + result.stderr)
                    return [json.loads(line) for line in result.stdout.splitlines()]

                first = ask("--effort", "high", "first")
                self.assert_round_trip(first)
                sid = first[0]["start"]["session_id"]
                log = home / "sessions" / f"{sid}.jsonl"
                before = log.read_bytes()
                records = [json.loads(line) for line in before.splitlines()]
                assistants = [m for r in records for m in r["messages"] if m["role"] == "assistant"]
                self.assertEqual(len(assistants), 2)
                for assistant in assistants:
                    c = assistant["continuation"]
                    self.assertEqual((c["provider"], c["model"], c["effort"]),
                                     (provider, original_model, "high"))
                    self.assertTrue(c["items"])
                    self.assertTrue(c["includes_output"])
                if provider == "anthropic":
                    self.assertEqual(assistants[0]["continuation"]["items"][0]["signature"], "opaque-signature")
                else:
                    self.assertEqual(assistants[0]["continuation"]["items"][0]["encrypted_content"], "opaque-response")
                    self.assertEqual(assistants[-1]["continuation"]["response_id"], "r2")

                env.update(NIB_PROVIDER="chat_completions", NIB_MODEL="other",
                           NIB_BASE_URL="http://127.0.0.1:1", NIB_CONTEXT_WINDOW="1")
                second = ask("--resume", sid, "--effort", "low", "second")
                self.assertEqual(second[0]["start"]["session_id"], sid)
                self.assertEqual(second[-1]["end"]["steps"], 1)
                self.assertTrue(log.read_bytes().startswith(before))
                self.assertEqual(len(mock.posts), 3)
                path, headers, body = mock.posts[-1]
                self.assertEqual(body["model"], original_model)
                headers = {k.lower(): v for k, v in headers.items()}
                if provider == "anthropic":
                    self.assertEqual(headers["x-api-key"], KEY)
                    self.assertEqual(path, "/v1/messages")
                    assistant = next(m for m in body["messages"] if m["role"] == "assistant")
                    self.assertEqual(assistant["content"], assistants[0]["continuation"]["items"])
                    self.assertEqual(body["messages"][1]["output_config"], {"effort": "high"})
                    self.assertEqual(body["messages"][-1]["output_config"], {"effort": "low"})
                else:
                    self.assertEqual(headers["authorization"], f"Bearer {KEY}")
                    self.assertEqual(path, "/codex/responses" if provider == "codex" else "/responses")
                    self.assertEqual(headers.get("chatgpt-account-id"), ACCOUNT if provider == "codex" else None)
                    history = body["input"]
                    self.assertEqual([m["encrypted_content"] for m in history if m.get("type") == "reasoning"],
                                     ["opaque-response", "opaque-response"])
                    self.assertEqual([m["phase"] for m in history if m.get("role") == "assistant"],
                                     ["commentary", "final_answer"])
                    self.assertEqual(history[-1], {"role":"user","content":"second"})
                    self.assertEqual(next(m for m in history if m.get("type") == "custom_tool_call_output")["call_id"],
                                     "call_1")
                def select_model(model):
                    rows = [json.loads(line) for line in log.read_bytes().splitlines()]
                    length = rows[-1]["from"] + len(rows[-1]["messages"])
                    with log.open("a") as fp:
                        fp.write(json.dumps({"from": length, "model": model, "messages": []}) + "\n")

                changed_model = "claude-haiku-5-5" if provider == "anthropic" else "gpt-6.2-astra"
                select_model(changed_model)
                ask("--resume", sid, "different model")
                body = mock.posts[-1][2]
                self.assertEqual(body["model"], changed_model)
                if provider == "anthropic":
                    assistant_blocks = [b for m in body["messages"] if m["role"] == "assistant" for b in m["content"]]
                    self.assertEqual([b["type"] for b in assistant_blocks], ["tool_use", "text", "text"])
                    self.assertEqual(assistant_blocks[0]["id"], "call_1")
                else:
                    history = body["input"]
                    self.assertFalse(any(m.get("type") == "reasoning" for m in history))
                    self.assertTrue(any(m.get("content") == "working" for m in history))
                    call = next(m for m in history if m.get("type") == "custom_tool_call")
                    result = next(m for m in history if m.get("type") == "custom_tool_call_output")
                    self.assertEqual((call["call_id"], call["input"]), ("call_1", CODE))
                    self.assertEqual(result["call_id"], "call_1")
                    self.assertIn("42", result["output"])

                select_model(original_model)
                ask("--resume", sid, "original model again")
                body = mock.posts[-1][2]
                self.assertEqual(body["model"], original_model)
                if provider == "anthropic":
                    assistant = next(m for m in body["messages"] if m["role"] == "assistant")
                    self.assertEqual(assistant["content"], assistants[0]["continuation"]["items"])
                else:
                    self.assertEqual(len([m for m in body["input"] if m.get("type") == "reasoning"]), 3)
                self.assertFalse(mock.errors)
                # Missing credentials for the persisted service must fail
                # before any request; do not silently use the startup key.
                (home / "auth.json").unlink()
                before_requests = len(mock.posts)
                result = subprocess.run([str(BIN),"ask","--json","--resume",sid,"signed out"],
                                        env=env,cwd=cwd,capture_output=True,text=True,timeout=20)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("login", result.stdout + result.stderr)
                self.assertNotIn(KEY, result.stdout + result.stderr)
                self.assertEqual(len(mock.posts), before_requests)

    def test_legacy_opaque_reasoning_and_unknown_model(self):
        for provider in ("codex", "openai", "anthropic"):
            with self.subTest(provider=provider):
                mock, cwd, env = self.setup_mock(provider, "normal", False, "sse", None)
                home = Path(cwd)
                env["CODEX_HOME"] = str(home / "codex-home")
                model = env["NIB_MODEL"]
                opaque = "synthetic-" + "x" * 100001
                if provider == "anthropic":
                    item = {"type":"thinking","thinking":"thought","signature":opaque,"opaque":{"tag":["preserve",17]}}
                else:
                    item = {"type":"reasoning","encrypted_content":opaque,"summary":[]}
                directory = home / "sessions"
                directory.mkdir()
                sid = "c" * 32
                log = directory / f"{sid}.jsonl"
                # A legacy reasoning-only record must not swallow portable
                # text/calls. A record missing the origin model is not replayable.
                def assistant(text, reasoning):
                    return {"role":"assistant","content":text,"reasoning":reasoning}
                reasoning = {"provider":provider,"data":json.dumps([item])}
                rows = [
                    {"provider":provider,"model":model,"cwd":cwd,"messages":[{"role":"system","content":"base"}]},
                    {"from":1,"model":model,"effort":"high","messages":[
                        {"role":"user","content":"one"}, assistant("known", reasoning)]},
                    {"from":3,"messages":[{"role":"user","content":"two"}, assistant("unknown", reasoning)]},
                ]
                log.write_text("".join(json.dumps(row)+"\n" for row in rows))
                result = subprocess.run([str(BIN),"ask","--json","--resume",sid,"third"], env=env,
                                        cwd=cwd, capture_output=True, text=True, timeout=20)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertNotIn(opaque, result.stdout + result.stderr)
                body = mock.posts[0][2]
                if provider == "anthropic":
                    assistants = [m["content"] for m in body["messages"] if m["role"] == "assistant"]
                    self.assertEqual(assistants, [[item, {"type":"text","text":"known"}],
                                                  [{"type":"text","text":"unknown"}]])
                else:
                    history = body["input"]
                    self.assertEqual([m for m in history if m.get("type") == "reasoning"], [item])
                    self.assertEqual([m["content"] for m in history if m.get("role") == "assistant"],
                                     ["known","unknown"])

    def test_gpt_62_minimum_reasoning(self):
        for model in ("gpt-6.2-sol","gpt-6.2-astra"):
            mock, events = self.execute("openai",custom=True,effort="off",model=model)
            self.assert_round_trip(events)
            self.assertTrue(all(body["reasoning"]=={"effort":"low"} for _,_,body in mock.posts))

    def test_errors_and_retry(self):
        mock, events = self.execute("openai",mode="unauthorized",custom=True,ok=False)
        self.assertEqual(len(mock.posts),1)
        self.assertIn("401",events[-1]["error"]["message"])
        mock, events = self.execute("openai",mode="fatal",custom=True,ok=False)
        self.assertEqual(len(mock.posts),1)
        self.assertIn("invalid_prompt",events[-1]["error"]["message"])
        self.assertEqual(events[-1]["error"]["steps"],0)
        mock, events = self.execute("openai",mode="http-retry",custom=True)
        self.assertEqual(len(mock.posts),2)
        self.assertEqual(events[-1]["end"]["text"],"mock answer")
        self.assertEqual(next(e["retry"]["delay_ms"] for e in events if "retry" in e),1000)

    def test_partial_visible_not_replayed(self):
        for provider, custom in (("openai",True),("anthropic",False)):
            mock,events = self.execute(provider,custom=custom,mode="partial",ok=False)
            self.assertEqual(len(mock.posts),1)
            self.assertFalse(any("run_start" in e or "end" in e for e in events))
            self.assertEqual(events[-1]["error"]["steps"],0)

    def test_malformed_completion_never_commits(self):
        for provider in ("openai", "anthropic"):
            with self.subTest(provider=provider):
                mock, events = self.execute(provider, mode="malformed-completion", ok=False)
                self.assertEqual(len(mock.posts), 1)
                self.assertFalse(any("run_start" in e or "end" in e for e in events))
                self.assertIn("InvalidResponse", events[-1]["error"]["message"])
                self.assertEqual(events[-1]["error"]["steps"], 0)

    def test_oversized_event_never_commits(self):
        for provider in ("openai", "anthropic"):
            with self.subTest(provider=provider):
                mock, events = self.execute(provider, mode="oversized-event", ok=False)
                self.assertEqual(len(mock.posts), 1)
                self.assertFalse(any("run_start" in e or "end" in e for e in events))
                self.assertIn("exceeds limit", events[-1]["error"]["message"])
                self.assertEqual(events[-1]["error"]["steps"], 0)

    def test_partial_arguments_without_done(self):
        mock,events = self.execute("xai",mode="partial-tool",ok=False)
        self.assertEqual(len(mock.posts),5)
        self.assertIn("IncompleteResponse",events[-1]["error"]["message"])
        self.assertFalse(any("run_start" in e for e in events))

    def test_codex_replay_discards_failed_text(self):
        mock,events = self.execute("codex",custom=True,mode="codex-retry")
        self.assertEqual(len(mock.posts),2)
        self.assertEqual(mock.posts[0][2],mock.posts[1][2])
        self.assertEqual(events[-1]["end"]["text"],"mock answer")
        self.assertEqual(events[-1]["end"]["steps"],1)
        self.assertEqual(events[-1]["end"]["usage"]["prompt_tokens"],100)

    def test_websocket_incremental_and_turn_state(self):
        mock,events = self.execute("codex",custom=True,transport="websocket")
        self.assert_round_trip(events)
        self.assertEqual(len(mock.handshakes),1)
        path,headers = mock.handshakes[0]
        headers = {k.lower():v for k,v in headers.items()}
        self.assertEqual(path,"/codex/responses")
        self.assertEqual(headers["openai-beta"],"responses_websockets=2026-02-06")
        self.assertEqual(headers["authorization"],f"Bearer {KEY}")
        self.assertEqual(headers["chatgpt-account-id"],ACCOUNT)
        self.assertEqual(mock.posts,[])
        self.assertEqual(len(mock.frames),2)
        self.assertEqual(mock.frames[0]["type"],"response.create")
        self.assertNotIn("previous_response_id",mock.frames[0])
        self.assertEqual(mock.frames[1]["previous_response_id"],"r1")
        self.assertEqual(mock.frames[1]["client_metadata"],{"x-codex-turn-state":"mock-turn"})
        self.assertEqual(len(mock.frames[1]["input"]),1)
        self.assertEqual(mock.frames[1]["input"][0]["type"],"custom_tool_call_output")
        self.assertGreaterEqual(mock.pongs,1)

    def test_websocket_previous_missing_and_stale(self):
        mock,events = self.execute("codex",custom=True,transport="websocket",mode="previous-missing")
        self.assert_round_trip(events)
        self.assertEqual(len(mock.handshakes),1)
        self.assertEqual(len(mock.frames),3)
        self.assertEqual(mock.frames[1]["previous_response_id"],"r1")
        self.assertNotIn("previous_response_id",mock.frames[2])
        self.assertTrue(any(m.get("encrypted_content")=="opaque-response" for m in mock.frames[2]["input"]))
        mock,events = self.execute("codex",custom=True,transport="websocket",mode="stale")
        self.assert_round_trip(events)
        self.assertEqual(len(mock.handshakes),2)
        self.assertNotIn("previous_response_id",mock.frames[-1])
        self.assertFalse(any("retry" in e for e in events))

    def test_responses_independent_deadlines(self):
        for mode, limits, expected in (
            ("byte-stall", {"NIB_STREAM_IDLE_TIMEOUT_S":"1", "NIB_STREAM_CONTENT_TIMEOUT_S":"5"}, "Stream idle timeout"),
            ("content-stall", {"NIB_STREAM_IDLE_TIMEOUT_S":"5", "NIB_STREAM_CONTENT_TIMEOUT_S":"1"}, "Stream content idle timeout"),
            ("content-stall", {"NIB_STREAM_IDLE_TIMEOUT_S":"5", "NIB_STREAM_CONTENT_TIMEOUT_S":"5"}, "Model request timeout"),
        ):
            with self.subTest(mode=mode, expected=expected):
                mock, events = self.execute("openai", custom=True, mode=mode, ok=False,
                    overrides={"NIB_REQUEST_TIMEOUT_S": "1" if expected.startswith("Model") else "5", **limits})
                self.assertIn(expected, events[-1]["error"]["message"])
                self.assertEqual(len(mock.posts),1)
                self.assertEqual(events[-1]["error"]["steps"],0)

    def test_websocket_cancellation_closes_socket(self):
        mock, cwd, env = self.setup_mock("codex","stall",True,"websocket",None)
        process = subprocess.Popen([str(BIN),"ask","--json","cancel"], cwd=cwd, env=env,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        try:
            self.assertTrue(mock.stall_started.wait(5))
            process.send_signal(signal.SIGINT)
            stdout, stderr = process.communicate(timeout=5)
            self.assertNotEqual(process.returncode, 0)
            self.assertIn("canceled",stdout.lower(),stdout+stderr)
            self.assertTrue(mock.socket_closed.wait(3))
            self.assertEqual(mock.posts,[])
            self.assertEqual(len(mock.frames),1)
        finally:
            if process.poll() is None:
                process.kill()
                process.communicate()

    def test_websocket_fallback(self):
        for mode in ("fallback","bad-accept","frame-error","fallback-visible"):
            with self.subTest(mode=mode):
                mock,events = self.execute("codex",custom=True,transport="websocket",mode=mode)
                self.assertEqual(len(mock.handshakes),1)
                self.assertEqual(len(mock.posts),1)
                self.assertEqual(events[-1]["end"]["text"],"mock answer")
                self.assertEqual(events[-1]["end"]["steps"],1)
                self.assertFalse(any("run_start" in e for e in events))
                self.assertNotIn("previous_response_id",mock.posts[0][2])


if __name__ == "__main__":
    unittest.main()
