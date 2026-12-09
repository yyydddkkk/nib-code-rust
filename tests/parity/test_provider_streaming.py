"""Offline Chat Completions gate for the first migration slice.

Pinned reference: 87d4578afce2723267de4599b8df178185e200c8.
The timing probes retain the reference byte cadence and stall behavior. This gate
covers wire and observable JSON behavior. Companion evidence includes:
* tests/parity/test_session_metrics.py for persisted metrics and replay boundaries
  (owned by session-log).
* src/provider/{tests,metrics,transport_tests}.rs for argument timing, bounded
  slots, retry event ordering, actual DNS/TLS cancellation and task cleanup.
* src/provider/tests.rs and tests/parity/test_provider_summary.py for omitted
  null fields, reasoning replay, and tool-free request encoding and summaries.
  Interactive ask always advertises a tool.
The native Linux pending TCP handshake fixture is run separately by migrate.py.
Codex diagnostic detail requires separate review. Passing this gate alone does not establish full slice parity.
Run with NIB_TEST_BIN or target/debug/nib, never with a configured live provider.
"""
import http.server
import json
import os
from pathlib import Path
import queue
import signal
import socket
import subprocess
import tempfile
import threading
import time
import traceback
import unittest

BIN = Path(os.environ.get(
    "NIB_TEST_BIN", Path(__file__).resolve().parents[2] / "target/debug/nib"
)).resolve()
KEY = "fake-stream-key-must-not-be-echoed"
MODEL = "mock-stream-model"


def frame(**fields):
    return ("data: " + json.dumps(fields) + "\n\n").encode()


def delta(**fields):
    return frame(choices=[{"index": 0, "delta": fields}])


def usage(prompt=100, completion=7, hit=8, write=0):
    return dict(prompt_tokens=prompt, completion_tokens=completion,
                prompt_cache_hit_tokens=hit, prompt_cache_write_tokens=write)


class Mock(http.server.ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, provider="chat_completions"):
        self.provider = provider
        self.lock = threading.Lock()
        self.stopping = threading.Event()
        self.requests = []
        self.errors = []
        self.serve = None
        self.reject_upload = False
        super().__init__(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.serve_forever,
                                       kwargs={"poll_interval": .02}, daemon=True)
        self.thread.start()

    def observed(self):
        with self.lock:
            return self.requests[:]

    def handle_error(self, request, address):
        with self.lock:
            self.errors.append(traceback.format_exc())

    def close(self):
        self.stopping.set()
        self.shutdown()
        self.server_close()
        self.thread.join(timeout=3)


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def handle_expect_100(self):
        if self.server.reject_upload:
            self.respond()
            self.close_connection = True
            return False
        return super().handle_expect_100()

    def log_message(self, *_):
        pass

    def begin(self):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Transfer-Encoding", "chunked")
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.flush()

    def chunk(self, data):
        self.wfile.write(b"%x\r\n" % len(data) + data + b"\r\n")
        self.wfile.flush()

    def finish_stream(self, reason="stop", tokens=None):
        choice = {"delta": {}}
        if reason is not None:
            choice["finish_reason"] = reason
        self.chunk(frame(choices=[choice]))
        self.chunk(frame(choices=[], usage=tokens if tokens is not None else {
            "prompt_tokens": 100, "completion_tokens": 7, "prompt_cache_hit_tokens": 8,
        }))
        self.chunk(b"data: [DONE]\n\n")
        self.wfile.write(b"0\r\n\r\n")
        self.wfile.flush()

    def pause(self, seconds):
        self.server.stopping.wait(seconds)

    def do_POST(self):
        try:
            self.respond()
        except (BrokenPipeError, ConnectionResetError):
            # Expected when a watchdog, cancellation or early response closes the socket.
            pass

    def respond(self):
        length = int(self.headers["Content-Length"])
        request = {"at": time.monotonic(), "path": self.path,
                   "auth": self.headers.get("Authorization"), "length": length}
        if self.server.reject_upload:
            # Deliberately do not drain the request body, matching the pinned 413 fixture.
            with self.server.lock:
                self.server.requests.append(request)
            body = b"request body exceeds gateway limit"
            self.send_response(413)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(body)
            self.wfile.flush()
            self.connection.shutdown(socket.SHUT_WR)
            return

        request["body"] = json.loads(self.rfile.read(length))
        with self.server.lock:
            self.server.requests.append(request)
            attempt = len(self.server.requests)
        if self.server.serve is None:
            raise AssertionError("no mock response configured")
        self.server.serve(self, request["body"], attempt)


def timed_stream(prompt):
    """Shared Chat and Codex wire probes from pinned mock_stream_idle.py."""
    def serve(h, _body, attempt):
        codex = h.server.provider == "codex"

        def text(value):
            return frame(type="response.output_text.delta", delta=value) if codex else delta(content=value)

        def reasoning(value):
            return frame(type="response.reasoning_summary_text.delta", delta=value) if codex else delta(reasoning_content=value)

        def complete():
            if not codex:
                return h.finish_stream()
            h.chunk(frame(type="response.output_item.done", output_index=0, item={
                "type":"message", "role":"assistant",
                "content":[{"type":"output_text", "text":"complete"}]}))
            h.chunk(frame(type="response.completed", response={"status":"completed",
                "usage":{"input_tokens":100,"output_tokens":7}}))
            h.wfile.write(b"0\r\n\r\n")
            h.wfile.flush()

        if prompt == "request-before-headers" and attempt == 1:
            h.pause(10)
            return
        h.begin()
        if prompt in ("content-heartbeats", "content-metadata", "request-progress") and attempt == 1:
            for _ in range(12):
                if prompt == "content-heartbeats":
                    data = b": heartbeat\n\n"
                elif prompt == "content-metadata":
                    data = frame(type="response.metadata") if codex else frame(choices=[])
                else:
                    # Argument bytes count as content but are not emitted text/reasoning.
                    data = reasoning("thinking") if codex else delta(tool_calls=[{"index": 0, "function": {"arguments": "thinking"}}])
                h.chunk(data)
                h.pause(.2)
            return
        if prompt == "content-progress":
            for _ in range(7):
                h.chunk(reasoning("thinking"))
                h.pause(.2)
        if prompt == "visible-partial" and (not codex or attempt == 1):
            h.chunk(text("discarded visible partial"))
            h.pause(10)
            return
        if (prompt == "retry" and attempt == 1) or prompt == "exhausted":
            if prompt == "retry":
                h.chunk(b": failed attempt bytes\n\n")
            # No terminal frame: EOF fallback must not masquerade as watchdog success.
            h.pause(10)
            return
        if prompt == "delayed-first-body":
            h.pause(.65)
            h.chunk(text("complete"))
            h.pause(.15)
            complete()
            return
        if prompt == "heartbeats":
            for _ in range(4):
                h.chunk(b": heartbeat\n\n")
                h.pause(.35)
        elif prompt == "partial-bytes":
            data = text("complete")
            for part in (data[:1], data[1:3], data[3:5], data[5:7]):
                h.chunk(part)
                h.pause(.35)
            h.chunk(data[7:])
            complete()
            return
        else:
            h.chunk(b": ready\n\n")
            h.pause(.2)
        h.chunk(text("complete"))
        if prompt == "short-pauses":
            h.pause(.25)
        complete()
    return serve


class StreamIdleTests:
    provider = "chat_completions"

    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="nib-provider-stream-")
        self.addCleanup(temporary.cleanup)
        self.tmp = Path(temporary.name)
        self.cwd = self.tmp / "project"
        self.cwd.mkdir()
        (self.cwd / ".git").mkdir()
        # Allow only runtime essentials, never inherited provider/proxy/auth settings.
        self.env = {key: os.environ[key] for key in
                    ("PATH", "LANG", "LC_ALL", "SYSTEMROOT", "WINDIR")
                    if key in os.environ}
        self.env.update(
            HOME=str(self.tmp), USERPROFILE=str(self.tmp),
            NIB_HOME=str(self.tmp / "nib"), CODEX_HOME=str(self.tmp / "codex"),
            XDG_CONFIG_HOME=str(self.tmp / "config"), XDG_DATA_HOME=str(self.tmp / "data"),
            XDG_CACHE_HOME=str(self.tmp / "cache"),
            NIB_PROVIDER="chat_completions", NIB_API_KEY=KEY, NIB_MODEL=MODEL,
            NIB_REASONING_EFFORT="high", NIB_CONTEXT_WINDOW="128000",
            NIB_STREAM_IDLE_TIMEOUT_S="1", NIB_STREAM_CONTENT_TIMEOUT_S="30",
            NIB_REQUEST_TIMEOUT_S="30", NO_PROXY="127.0.0.1,localhost",
        )
        self.server = None
        self.addCleanup(self.close_mock)
        self.new_mock()

    def close_mock(self):
        if self.server is not None:
            server, self.server = self.server, None
            server.close()
            self.assertFalse(server.errors, "\n".join(server.errors))

    def new_mock(self, serve=None):
        self.close_mock()
        self.server = Mock(self.provider)
        self.server.serve = serve
        self.env["NIB_BASE_URL"] = f"http://127.0.0.1:{self.server.server_port}/v1"

    def command(self, prompt, *args):
        return [str(BIN), "ask", "--json", prompt, *args]

    def assert_events(self, events, returncode, stderr, *, ok=True):
        self.assertEqual(returncode, 0 if ok else 1, (events, stderr))
        self.assertEqual(stderr, "")
        self.assertTrue(events)
        self.assertTrue(all(isinstance(event, dict) and len(event) == 1
                            for event in events), events)
        self.assertIn("start", events[0])
        terminal = "end" if ok else "error"
        self.assertIn(terminal, events[-1])
        self.assertFalse(any("end" in e or "error" in e for e in events[:-1]), events)
        self.assertNotIn(KEY, json.dumps(events))
        return events

    def ask(self, prompt, *args, ok=True, env=None, stdin=None, timeout=40):
        start = time.monotonic()
        result = subprocess.run(self.command(prompt, *args), cwd=self.cwd,
                                env=self.env if env is None else env, input=stdin,
                                capture_output=True, text=True, timeout=timeout)
        self.elapsed = time.monotonic() - start
        try:
            events = [json.loads(line) for line in result.stdout.splitlines()]
        except ValueError:
            self.fail(f"not JSON lines: {result.stdout!r}; stderr={result.stderr!r}")
        return self.assert_events(events, result.returncode, result.stderr, ok=ok)

    def values(self, events, key):
        return [event[key] for event in events if key in event]

    def text(self, events, kind="text"):
        return "".join(d["text"] for d in self.values(events, "delta")
                       if d["kind"] == kind)

    def assert_timeout(self, message, kind="idle"):
        self.assertRegex(message, {
            "idle": r"(?i)stream\s*idle\s*timeout",
            "content": r"(?i)stream\s*content\s*(?:idle\s*)?timeout",
            "request": r"(?i)(?:model\s*)?request\s*timeout",
        }[kind])
        self.assertRegex(message, r"\b1\s*(?:s\b|second)")

    def assert_complete(self, events, text="complete", steps=1):
        self.assertEqual(events[-1]["end"]["text"], text)
        self.assertEqual(events[-1]["end"]["steps"], steps)

    def assert_usage(self, actual, expected):
        for field, value in expected.items():
            self.assertEqual(actual[field], value, (field, actual))

    def assert_retries(self, events, count, kind="idle"):
        retries = self.values(events, "retry")
        self.assertEqual([r["attempt"] for r in retries], list(range(1, count + 1)))
        self.assertEqual([r["delay_ms"] for r in retries],
                         [1000 * 2**i for i in range(count)])
        for retry in retries:
            self.assert_timeout(retry["reason"], kind)
        return retries

    def test_main_retries_idle_attempt(self):
        self.server.serve = timed_stream("retry")
        events = self.ask("retry")
        self.assert_complete(events)
        self.assertEqual(self.text(events), "complete")
        self.assert_retries(events, 1)
        self.assertEqual(len(self.values(events, "step")), 1)
        self.assertLess(next(i for i, e in enumerate(events) if "retry" in e),
                        next(i for i, e in enumerate(events) if "delta" in e))
        attempts = self.server.observed()
        self.assertEqual(len(attempts), 2)
        gap = attempts[1]["at"] - attempts[0]["at"]
        self.assertGreaterEqual(gap, 1.75, attempts)
        self.assertLess(gap, 4, attempts)
        self.assertEqual(attempts[0]["body"], attempts[1]["body"])
        self.assert_usage(events[-1]["end"]["usage"], usage(hit=0 if self.provider == "codex" else 8))

    def test_exhausted_retries_fail_clearly(self):
        self.server.serve = timed_stream("exhausted")
        events = self.ask("exhausted", ok=False)
        error = events[-1]["error"]
        self.assert_timeout(error["message"])
        self.assert_retries(events, 4)
        self.assertEqual(len(self.server.observed()), 5)
        self.assertEqual(error["steps"], 0)
        self.assertFalse(self.values(events, "delta"))
        self.assert_usage(error["usage"], usage(0, 0, 0))

    def test_content_and_request_deadlines(self):
        for prompt, kind in (("content-heartbeats", "content"),
                             ("content-metadata", "content"),
                             ("request-progress", "request"),
                             ("request-before-headers", "request")):
            with self.subTest(prompt=prompt):
                self.new_mock(timed_stream(prompt))
                self.env.update(NIB_STREAM_IDLE_TIMEOUT_S="3",
                                NIB_STREAM_CONTENT_TIMEOUT_S="1" if kind == "content" else "3",
                                NIB_REQUEST_TIMEOUT_S="1" if kind == "request" else "3")
                events = self.ask(prompt)
                self.assert_complete(events)
                self.assert_retries(events, 1, kind)
                attempts = self.server.observed()
                self.assertEqual(len(attempts), 2)
                # A 1s failed attempt followed by 1s backoff, not fixture EOF
                # (2.4s of progress or 10s before headers).
                gap = attempts[1]["at"] - attempts[0]["at"]
                self.assertGreaterEqual(gap, 1.75, attempts)
                self.assertLess(gap, 3, attempts)
                self.assertEqual(attempts[0]["body"], attempts[1]["body"])
                self.assertEqual(self.text(events), "complete")
                if self.provider == "codex" and prompt == "request-progress":
                    self.assertRegex(self.text(events, "reasoning"), r"^(thinking)+$")
                else:
                    self.assertEqual(self.text(events, "reasoning"), "")

    def test_reasoning_progress_extends_content_deadline(self):
        self.server.serve = timed_stream("content-progress")
        self.env.update(NIB_STREAM_IDLE_TIMEOUT_S="3", NIB_STREAM_CONTENT_TIMEOUT_S="1",
                        NIB_REQUEST_TIMEOUT_S="3")
        events = self.ask("content-progress")
        self.assert_complete(events)
        self.assertFalse(self.values(events, "retry"))
        self.assertEqual(len(self.server.observed()), 1)
        self.assertEqual(self.text(events, "reasoning"), "thinking" * 7)
        self.assertEqual(self.text(events), "complete")
        self.assertGreater(self.elapsed, 1.2)

    def assert_kept_alive(self, prompt, minimum):
        self.server.serve = timed_stream(prompt)
        events = self.ask(prompt)
        self.assert_complete(events)
        self.assertEqual(self.text(events), "complete")
        self.assertFalse(self.values(events, "retry"))
        self.assertEqual(len(self.server.observed()), 1)
        self.assertGreaterEqual(self.elapsed, minimum)

    def test_pauses_shorter_than_timeout(self):
        self.assert_kept_alive("short-pauses", .4)

    def test_heartbeats_keep_stream_alive(self):
        self.assert_kept_alive("heartbeats", 1.2)

    def test_partial_bytes_without_newline_keep_stream_alive(self):
        self.assert_kept_alive("partial-bytes", 1.2)

    def test_first_body_wait_is_not_a_gap(self):
        # Wire success covers first body wait; the exact first_data_ms/max_gap_ms
        # distinction needs timing telemetry (the pinned test used Session records).
        self.assert_kept_alive("delayed-first-body", .6)


class ProviderStreamingTests(StreamIdleTests, unittest.TestCase):
    def test_visible_partial_preserves_replay_boundary(self):
        self.server.serve = timed_stream("visible-partial")
        events = self.ask("visible-partial", ok=False)
        self.assert_timeout(events[-1]["error"]["message"])
        self.assertEqual(len(self.server.observed()), 1)
        self.assertFalse(self.values(events, "retry"))
        self.assertEqual(self.text(events), "discarded visible partial")
        self.assertEqual(events[-1]["error"]["steps"], 0)
        self.assertLess(self.elapsed, 4)

    def test_sse_multiline(self):
        def serve(h, _body, _attempt):
            h.begin()
            h.chunk(b": keep-alive\r\nevent: x\r\n")
            h.chunk(b'data: {"choices":[{"delta":\r\n')
            h.chunk(b'data:{"content":"multi"}}]}\r\n\r\n\r\n')
            # Split a raw multibyte code point across HTTP chunks as well.
            data = 'data: {"choices":[{"delta":{"content":"线"}}]}\n\n'.encode()
            split = data.index("线".encode()) + 1
            h.chunk(data[:split])
            h.chunk(data[split:])
            h.finish_stream()
        self.server.serve = serve
        events = self.ask("multiline")
        self.assert_complete(events, "multi线")
        self.assertEqual(self.text(events), "multi线")
        self.assertFalse(self.values(events, "retry"))
        self.assertEqual(len(self.server.observed()), 1)

    def test_effort_wire(self):
        for effort, implicit in [(value, False) for value in
                                 ("high", "medium", "low", "default", "off", "none",
                                  "minimal", "xhigh", "max")] + [
                                      ("default", True), ("high", True), ("off", True)]:
            with self.subTest(effort=effort, implicit=implicit):
                self.new_mock(timed_stream("normal"))
                env = dict(self.env)
                if implicit and effort == "default":
                    env.pop("NIB_REASONING_EFFORT")
                else:
                    env["NIB_REASONING_EFFORT"] = effort if implicit else "high"
                events = self.ask("effort wire", *([] if implicit else ["--effort", effort]), env=env)
                self.assert_complete(events)
                self.assertEqual(self.values(events, "step"), [{"n": 1, "effort": effort}])
                requests = self.server.observed()
                self.assertEqual(len(requests), 1)
                body = requests[0]["body"]
                if effort in ("default", "off"):
                    # requestBody omits the field, rather than serializing null.
                    self.assertNotIn("reasoning_effort", body)
                else:
                    self.assertEqual(body["reasoning_effort"], effort)
                if effort == "default" or (implicit and effort!="off"):
                    self.assertNotIn("thinking", body)
                else:
                    self.assertEqual(body["thinking"], {"type": "disabled" if effort == "off" else "enabled"})
                tools = json.dumps(body["tools"])
                self.assertNotIn("effort", tools)
                self.assertNotIn("@run", tools)
                wire = json.dumps(body)
                for removed in ("run's effort", "effort-specific", "step_effort", "effort_source"):
                    self.assertNotIn(removed, wire)

    def test_request_shape(self):
        self.server.serve = timed_stream("normal")
        events = self.ask("hi", "--effort", "default")
        self.assert_complete(events)
        requests = self.server.observed()
        self.assertEqual(len(requests), 1)
        self.assertEqual(requests[0]["path"], "/v1/chat/completions")
        self.assertEqual(requests[0]["auth"], "Bearer " + KEY)
        body = requests[0]["body"]
        self.assertEqual(body["model"], MODEL)
        self.assertIs(body["stream"], True)
        self.assertEqual(body["stream_options"], {"include_usage": True})
        self.assertEqual(body["messages"][-1], {"role": "user", "content": "hi"})
        self.assertNotIn("max_tokens", body)
        self.assertNotIn("response_format", body)
        self.assertNotIn("reasoning_effort", body)
        self.assertNotIn("thinking", body)
        for message in body["messages"]:
            self.assertNotIn(None, message.values(), message)
        self.assertEqual([tool["function"]["name"] for tool in body["tools"]], ["run", "rerun"])

    def test_chat_completion_consistency(self):
        example = 'Quoted example: <｜DSML｜tool_calls><｜DSML｜invoke name="run">console.log("example")</｜DSML｜invoke></｜DSML｜tool_calls>'
        code = 'console.log("fragmented");'
        args = json.dumps({"code": code})
        for structured, reason in ((False, "tool_calls"), (False, "stop"), (False, None),
                                   (True, "tool_calls"), (True, None)):
            with self.subTest(structured=structured, reason=reason):
                def serve(h, body, _attempt):
                    h.begin()
                    has_result = any(m["role"] == "tool" for m in body["messages"])
                    h.chunk(delta(content=example))
                    if structured and not has_result:
                        h.chunk(delta(tool_calls=[{"index": 0, "id": "call_1",
                                                  "function": {"name": "run", "arguments": args[:9]}}]))
                        h.chunk(delta(tool_calls=[{"index": 0, "function": {"arguments": args[9:]}}]))
                    h.finish_stream("stop" if has_result else reason, {"prompt_tokens": 10})
                self.new_mock(serve)
                inconsistent = not structured and reason == "tool_calls"
                events = self.ask("check completion", ok=not inconsistent)
                if inconsistent:
                    self.assertIn("InvalidResponse", events[-1]["error"]["message"])
                else:
                    self.assert_complete(events, example, 2 if structured else 1)
                requests = self.server.observed()
                self.assertEqual(len(requests), 2 if structured else 1)
                self.assertFalse(self.values(events, "retry"))
                self.assertEqual(self.text(events), example * (2 if structured else 1))
                self.assertEqual(self.values(events, "run_start"), [code] if structured else [])
                self.assertEqual([r["ok"] for r in self.values(events, "run_end")],
                                 [True] if structured else [])
                if structured:
                    history = requests[1]["body"]["messages"]
                    self.assertEqual(history[-2]["tool_calls"][0]["function"]["arguments"], args)
                    self.assertEqual(history[-1]["role"], "tool")
                    self.assertEqual(history[-1]["tool_call_id"], "call_1")
                    self.assertIn("fragmented", history[-1]["content"])

    def test_fragmented_tool_arguments_and_usage(self):
        code = "6 * 7"
        arguments = json.dumps({"code": code})
        def serve(h, _body, attempt):
            h.begin()
            if attempt == 1:
                # ID/name and arguments in different chunks; arguments are not text.
                h.chunk(frame(id="x", choices=[{"index": 0, "delta": {
                    "content": "hi", "reasoning_content": None,
                    "tool_calls": [{"index": 0, "id": "call_1", "type": "function",
                                    "function": {"name": "run", "arguments": arguments[:4]}}],
                }}], usage={"prompt_tokens": 5, "completion_tokens": 1,
                            "prompt_cache_hit_tokens": 4, "total_tokens": 6}))
                h.pause(.1)
                h.chunk(delta(reasoning_content="r"))
                h.chunk(delta(tool_calls=[{"index": 0, "function": {"arguments": arguments[4:9]}}]))
                h.pause(.1)
                h.chunk(delta(tool_calls=[{"index": 0, "function": {"arguments": arguments[9:]}}]))
                h.finish_stream("tool_calls", {"prompt_tokens": 5, "completion_tokens": 1,
                                        "prompt_cache_hit_tokens": 4})
            else:
                h.chunk(delta(content="answer"))
                h.finish_stream(tokens={"prompt_tokens": 10, "completion_tokens": 2,
                                 "prompt_cache_hit_tokens": 99,
                                 "prompt_tokens_details": {"cached_tokens": 3, "cache_write_tokens": 2}})
        self.server.serve = serve
        events = self.ask("fragmented arguments")
        self.assert_complete(events, "answer", 2)
        self.assertEqual(self.text(events), "hianswer")
        self.assertEqual(self.text(events, "reasoning"), "r")
        self.assert_usage(events[-1]["end"]["usage"], usage(15, 3, 7, 2))
        reported = self.values(events, "usage")
        # The reference can repeat a cumulative usage event after a Run.
        self.assertGreaterEqual(len(reported), 2)
        self.assertTrue(any(all(row.get(k) == v for k, v in usage(5, 1, 4).items())
                            for row in reported), reported)
        self.assert_usage(reported[-1], usage(15, 3, 7, 2))
        self.assertEqual(self.values(events, "run_start"), [code])
        self.assertEqual([r["ok"] for r in self.values(events, "run_end")], [True])
        self.assertFalse(self.values(events, "retry"))
        requests = self.server.observed()
        self.assertEqual(len(requests), 2)
        history = requests[1]["body"]["messages"]
        self.assertEqual(history[-2], {"role": "assistant", "content": "hi",
                                      "reasoning_content": "r", "tool_calls": [
                                          {"id": "call_1", "type": "function",
                                           "function": {"name": "run", "arguments": arguments}}]})
        self.assertEqual(history[-1]["role"], "tool")
        self.assertEqual(history[-1]["tool_call_id"], "call_1")
        self.assertIn("42", history[-1]["content"])

    def test_chat_preserves_http_rejection_during_upload(self):
        self.server.reject_upload = True
        self.server.socket.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 16 * 1024)
        events = self.ask("-", stdin="Start\n" + " " * (3 * 1024 * 1024) + "\nEnd", ok=False)
        self.assertEqual(events[-1]["error"]["message"], "HTTP 413: request body exceeds gateway limit")
        self.assertFalse(self.values(events, "retry"))
        requests = self.server.observed()
        self.assertEqual(len(requests), 1)
        self.assertGreater(requests[0]["length"], 3 * 1024 * 1024)

    def cancel_on(self, prompt, predicate, sig=signal.SIGINT, *args):
        # Signal only after a flushed JSON event, not on a guessed startup delay.
        process = subprocess.Popen(self.command(prompt,*args), cwd=self.cwd, env=self.env,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                   text=True)
        lines = queue.Queue()
        def reader():
            for line in process.stdout:
                lines.put(line)
            lines.put(None)
        thread = threading.Thread(target=reader, daemon=True)
        thread.start()
        events = []
        sent = None
        wait_until = time.monotonic() + 6
        try:
            while True:
                remaining = wait_until - time.monotonic()
                self.assertGreater(remaining, 0, events)
                try:
                    line = lines.get(timeout=remaining)
                except queue.Empty:
                    self.fail(f"timed out waiting for cancellation/exit: {events}")
                if line is None:
                    break
                event = json.loads(line)
                events.append(event)
                if sent is None and predicate(event):
                    sent = time.monotonic()
                    process.send_signal(sig)
                    wait_until = sent + 2
            process.wait(timeout=max(.01, wait_until - time.monotonic()))
            self.assertIsNotNone(sent, events)
            self.assertLess(time.monotonic() - sent, 2)
            stderr = process.stderr.read()
            return self.assert_events(events, process.returncode, stderr, ok=False)
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=3)
            thread.join(timeout=3)
            process.stdout.close()
            process.stderr.close()

    def test_cancel_stream(self):
        self.server.serve = timed_stream("visible-partial")
        self.env["NIB_STREAM_IDLE_TIMEOUT_S"] = "30"
        events = self.cancel_on("cancel stream", lambda e: "delta" in e)
        self.assertRegex(events[-1]["error"]["message"], r"(?i)cancel")
        self.assertEqual(self.text(events), "discarded visible partial")
        self.assertFalse(self.values(events, "retry"))
        self.assertEqual(len(self.server.observed()), 1)
        self.assertEqual(events[-1]["error"]["steps"], 0)
        # A completed request with a long deadline must not wait for its watcher.
        self.new_mock(timed_stream("normal"))
        events = self.ask("complete before deadline", timeout=4)
        self.assert_complete(events)
        self.assertEqual(len(self.server.observed()), 1)

    def test_cancel_retry(self):
        self.server.serve = timed_stream("exhausted")
        events = self.cancel_on("cancel retry", lambda e: "retry" in e)
        self.assertRegex(events[-1]["error"]["message"], r"(?i)cancel")
        self.assert_retries(events, 1)
        self.assertEqual(len(self.server.observed()), 1)
        self.assertFalse(self.values(events, "delta"))
        self.assertEqual(events[-1]["error"]["steps"], 0)


if __name__ == "__main__":
    unittest.main(verbosity=2)
