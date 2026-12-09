"""Durable metrics from actual loopback Provider attempts.

Record assertions adapted from pinned tests/test_stream_idle.py
(87d4578afce2723267de4599b8df178185e200c8). Reuse the local streaming
fixture; no configured credentials or host tools.
"""
import json
from pathlib import Path
import unittest

import test_provider_streaming as streaming
from test_provider_streaming import timed_stream, delta, frame, usage

def stored_usage(*args,**kwargs):
    result=usage(*args,**kwargs)
    if result["prompt_cache_write_tokens"]==0:result.pop("prompt_cache_write_tokens")
    return result


class SessionMetrics(unittest.TestCase):
    provider = "chat_completions"
    setUp = streaming.ProviderStreamingTests.setUp
    close_mock = streaming.ProviderStreamingTests.close_mock
    new_mock = streaming.ProviderStreamingTests.new_mock
    command = streaming.ProviderStreamingTests.command
    assert_events = streaming.ProviderStreamingTests.assert_events
    ask = streaming.ProviderStreamingTests.ask
    values = streaming.ProviderStreamingTests.values
    assert_timeout = streaming.ProviderStreamingTests.assert_timeout
    assert_complete = streaming.ProviderStreamingTests.assert_complete
    assert_retries = streaming.ProviderStreamingTests.assert_retries

    def records(self, events):
        path = Path(self.env["NIB_HOME"]) / "sessions" / (events[0]["start"]["session_id"] + ".jsonl")
        return path, [json.loads(line) for line in path.read_text().splitlines()]

    def steps(self, events):
        return [r for r in self.records(events)[1] if "model_ms" in r]

    def assert_gap(self, step, minimum=100):
        gap = step["max_gap_ms"]
        self.assertIs(type(gap), int)
        self.assertGreaterEqual(gap, minimum, step)
        self.assertLess(gap, 1000, step)
        self.assertLessEqual(gap, step["model_ms"], step)
        last = step["model_attempts"][-1]
        self.assertEqual(gap, last["max_gap_ms"])
        self.assertEqual(step.get("max_content_gap_ms"), last.get("max_content_gap_ms"))
        self.assertNotIn("error_name",last)
        self.assertNotIn("detail",last)
        self.assertEqual(step["transport"], "sse")
        self.assertFalse(step["incremental"])
        self.assertEqual(step["attempts"], len(step["model_attempts"]))
        previous = 0
        for attempt in step["model_attempts"]:
            self.assertLessEqual(previous, attempt["start_ms"])
            self.assertLessEqual(attempt["start_ms"], attempt["end_ms"])
            self.assertLessEqual(attempt["end_ms"], step["model_ms"])
            previous = attempt["end_ms"]

    def test_main_retries_idle_attempt(self):
        # A failed attempt has a larger measured gap than the successful one,
        # not merely a long timeout after its final bytes.
        def serve(h, body, attempt):
            if attempt == 1:
                h.begin()
                h.chunk(b": failed bytes\n\n")
                h.pause(.65)
                h.chunk(b": another failed read\n\n")
                h.pause(10)
            else:
                timed_stream("short-pauses")(h, body, attempt)

        self.server.serve = serve
        events = self.ask("retry")
        self.assert_complete(events)
        self.assert_retries(events, 1)
        observed = self.server.observed()
        self.assertEqual(len(observed), 2)
        self.assertLess(observed[1]["at"] - observed[0]["at"], 4)
        step, = self.steps(events)
        self.assertEqual(step["attempts"], 2)
        self.assert_gap(step)
        failed, success = step["model_attempts"]
        self.assertEqual(failed["error_name"], "StreamIdleTimeout")
        self.assert_timeout(failed["detail"])
        self.assertGreater(failed["max_gap_ms"], step["max_gap_ms"])
        self.assertEqual(failed["content_bytes"], 0)
        self.assertLess(step["first_data_ms"], success["start_ms"])
        self.assertFalse(any(r.get("diagnostic") for r in self.records(events)[1]))

    def test_content_and_request_deadlines(self):
        for prompt, kind, name in (
            ("content-heartbeats", "content", "StreamContentTimeout"),
            ("content-metadata", "content", "StreamContentTimeout"),
            ("request-progress", "request", "ModelRequestTimeout"),
        ):
            with self.subTest(prompt=prompt):
                self.new_mock(timed_stream(prompt))
                self.env.update(NIB_STREAM_IDLE_TIMEOUT_S="3",
                                NIB_STREAM_CONTENT_TIMEOUT_S="1" if kind == "content" else "3",
                                NIB_REQUEST_TIMEOUT_S="1" if kind == "request" else "3")
                events = self.ask(prompt)
                self.assert_retries(events, 1, kind)
                step, = self.steps(events)
                self.assert_gap(step)
                failed, success = step["model_attempts"]
                self.assertEqual(failed["error_name"], name)
                self.assertGreater(failed["bytes"], 0)
                self.assertEqual(failed["content_bytes"] > 0, prompt == "request-progress")
                self.assertLess(failed["end_ms"] - failed["start_ms"], 2000)
                self.assertNotIn("error_name",success)
                self.assertEqual(step["code"], [])
                self.assertEqual(success["content_bytes"], len("complete"))
                self.assertEqual(step["usage"], stored_usage(hit=0 if self.provider=="codex" else 8))

    def test_kept_alive_and_delayed_first_body(self):
        for prompt in ("short-pauses", "heartbeats", "partial-bytes", "delayed-first-body", "content-progress"):
            with self.subTest(prompt=prompt):
                self.new_mock(timed_stream(prompt))
                if prompt == "content-progress":
                    self.env.update(NIB_STREAM_IDLE_TIMEOUT_S="3", NIB_STREAM_CONTENT_TIMEOUT_S="1",
                                    NIB_REQUEST_TIMEOUT_S="3")
                events = self.ask(prompt)
                self.assert_complete(events)
                self.assertFalse(self.values(events, "retry"))
                self.assertEqual(len(self.server.observed()), 1)
                step, = self.steps(events)
                self.assertEqual(step["attempts"], 1)
                self.assert_gap(step)
                if prompt in ("heartbeats", "partial-bytes", "content-progress"):
                    self.assertGreaterEqual(step["model_ms"], 1200)
                if prompt == "delayed-first-body":
                    self.assertGreaterEqual(step["first_data_ms"], 600)
                    self.assertLess(step["max_gap_ms"], 500)
                if prompt == "content-progress":
                    self.assertLess(step["max_content_gap_ms"], 1000)
                    self.assertGreater(step["model_attempts"][0]["content_bytes"], len("complete"))

    def test_exhausted_retries_fail_clearly(self):
        self.server.serve = timed_stream("exhausted")
        events = self.ask("exhausted", ok=False)
        self.assert_timeout(events[-1]["error"]["message"])
        self.assert_retries(events, 4)
        self.assertEqual(len(self.server.observed()), 5)
        self.assertEqual(events[-1]["error"]["steps"], 0)
        self.assertEqual(events[-1]["error"]["usage"], usage(0, 0, 0))
        header, row = self.records(events)[1]
        diagnostic = row["diagnostic"]
        self.assertEqual(diagnostic["error_name"], "StreamIdleTimeout")
        self.assertEqual(diagnostic["attempts"], 5)
        self.assert_timeout(diagnostic["message"])
        self.assertEqual(len(diagnostic["model_attempts"]), 5)
        for attempt in diagnostic["model_attempts"]:
            self.assertEqual(attempt["error_name"], "StreamIdleTimeout")
            self.assert_timeout(attempt["detail"])
        self.assertEqual(row["messages"], [])
        self.assertNotIn("model_ms", row)
        self.assertNotIn("usage", row)
        self.assertEqual([m["role"] for m in header["messages"]], ["system"])

    def test_visible_partial_preserves_replay_boundary(self):
        self.server.serve = timed_stream("visible-partial")
        events = self.ask("visible-partial", ok=False)
        self.assertEqual(len(self.server.observed()), 1)
        self.assertFalse(self.values(events, "retry"))
        self.assert_timeout(events[-1]["error"]["message"])
        self.assertTrue(any("discarded visible partial" in d.get("text", "") for d in self.values(events, "delta")))
        _, log = self.records(events)
        self.assertNotIn("discarded visible partial", json.dumps(log))
        self.assertEqual(log[-1]["messages"], [])
        self.assertEqual(log[-1]["diagnostic"]["error_name"], "StreamIdleTimeout")

    def test_resume_log_without_max_gap(self):
        self.server.serve = timed_stream("short-pauses")
        events = self.ask("short-pauses")
        path, log = self.records(events)
        for record in log:
            record.pop("max_gap_ms", None)
        path.write_text("".join(json.dumps(r) + "\n" for r in log))
        before = path.read_bytes()
        resumed = self.ask("resume", "--resume", path.stem)
        resumed_path, new_log = self.records(resumed)
        self.assertEqual(path, resumed_path)
        self.assert_complete(resumed)
        self.assertTrue(path.read_bytes().startswith(before))
        self.assertEqual(new_log[:len(log)], log)
        step, = new_log[len(log):]
        self.assert_gap(step)
        self.assertEqual(step["turn_step"], 1)
        self.assertEqual(resumed[-1]["end"]["usage"], usage(hit=0 if self.provider=="codex" else 8))
        body=self.server.observed()[-1]["body"]
        self.assertTrue(any(m.get("role") == "assistant" and m.get("content") == "complete"
                            for m in (body["input"] if self.provider=="codex" else body["messages"])))

    def test_codex_visible_partial_retry_records_only_success(self):
        auth = Path(self.env["CODEX_HOME"])
        auth.mkdir()
        (auth / "auth.json").write_text(json.dumps({"tokens": {
            "access_token": "fake-idle-access", "account_id": "fake-idle-account",
            "refresh_token": "fake-idle-refresh", "id_token": "fake-idle-id",
        }}))
        self.env.update(NIB_PROVIDER="codex", NIB_CODEX_TRANSPORT="sse")

        def serve(h, _body, attempt):
            h.begin()
            if attempt == 1:
                h.chunk(frame(type="response.output_text.delta", output_index=0,
                              delta="discarded visible partial"))
                h.pause(10)
                return
            h.chunk(b": ready\n\n")
            h.pause(.2)
            h.chunk(frame(type="response.output_text.delta", output_index=0, delta="complete"))
            h.chunk(frame(type="response.output_item.done", output_index=0,
                          item={"type": "message", "role": "assistant",
                                "content": [{"type": "output_text", "text": "complete"}]}))
            h.chunk(frame(type="response.completed", response={"status": "completed",
                          "usage": {"input_tokens": 100, "output_tokens": 7}}))

        self.server.serve = serve
        events = self.ask("visible-partial")
        self.assert_complete(events)
        self.assert_retries(events, 1)
        self.assertEqual(len(self.server.observed()), 2)
        self.assertTrue(any("discarded visible partial" in d.get("text", "") for d in self.values(events, "delta")))
        self.assertNotIn("discarded visible partial", json.dumps(self.records(events)[1]))
        step, = self.steps(events)
        self.assert_gap(step)
        self.assertEqual(step["attempts"], 2)
        self.assertEqual(step["model_attempts"][0]["error_name"], "StreamIdleTimeout")
        self.assertEqual(step["usage"], stored_usage(100, 7, 0))

    def test_usage_and_argument_timing_reset_across_steps(self):
        args = json.dumps({"code": "6 * 7"})
        def serve(h, _body, attempt):
            h.begin()
            if attempt == 1:
                # Discarded usage and argument bytes, no visible delta.
                h.chunk(frame(choices=[], usage={"prompt_tokens": 999, "completion_tokens": 999}))
                h.chunk(delta(tool_calls=[{"index": 0, "function": {"arguments": "discarded"}}]))
                h.pause(10)
            elif attempt == 2:
                h.chunk(delta(tool_calls=[{"index": 0, "id": "r1", "type": "function",
                                          "function": {"name": "run", "arguments": args[:5]}}]))
                h.pause(.2)
                h.chunk(delta(tool_calls=[{"index": 0, "function": {"arguments": args[5:]}}]))
                h.finish_stream("tool_calls", {"prompt_tokens": 20, "completion_tokens": 3,
                    "prompt_tokens_details": {"cached_tokens": 4, "cache_write_tokens": 2}})
            else:
                # All frames in one read: a single body observation has no gap.
                h.chunk(delta(content="complete") +
                        frame(choices=[{"delta": {}, "finish_reason": "stop"}]) +
                        frame(choices=[], usage={"prompt_tokens": 30, "completion_tokens": 5}) +
                        b"data: [DONE]\n\n")
        self.server.serve = serve
        events = self.ask("pure arithmetic")
        self.assert_complete(events, steps=2)
        first, second = self.steps(events)
        self.assert_gap(first)
        self.assertEqual(first["attempts"], 2)
        self.assertEqual(first["usage"], stored_usage(20, 3, 4, 2))
        self.assertEqual(second["usage"], stored_usage(30, 5, 0))
        self.assertEqual(events[-1]["end"]["usage"], usage(50, 8, 4, 2))
        code, = first["code"]
        self.assertEqual(code["tool_call_id"], "r1")
        self.assertEqual([p[1] for p in code["progress"]], [5, len(args)])
        self.assertGreaterEqual(code["first_ms"], first["model_attempts"][-1]["start_ms"])
        self.assertEqual(second["attempts"], 1)
        self.assertEqual(second["code"], [])
        self.assertIsNone(second.get("max_content_gap_ms"))
        self.assertLess(second["first_data_ms"], first["model_attempts"][-1]["start_ms"])
        for field in ("model_ms", "run_ms", "output_bytes"):
            self.assertEqual(events[-1]["end"]["timing"][field], first[field] + second[field])


class CodexMetrics(unittest.TestCase):
    provider="codex"
    close_mock=SessionMetrics.close_mock
    new_mock=SessionMetrics.new_mock
    command=SessionMetrics.command
    assert_events=SessionMetrics.assert_events
    ask=SessionMetrics.ask
    values=SessionMetrics.values
    assert_timeout=SessionMetrics.assert_timeout
    assert_complete=SessionMetrics.assert_complete
    assert_retries=SessionMetrics.assert_retries
    records=SessionMetrics.records
    steps=SessionMetrics.steps
    assert_gap=SessionMetrics.assert_gap

    def setUp(self):
        SessionMetrics.setUp(self)
        auth=Path(self.env["CODEX_HOME"]);auth.mkdir()
        (auth/"auth.json").write_text(json.dumps({"tokens":{"access_token":"synthetic-idle","account_id":"synthetic-account"}}))
        self.env.update(NIB_PROVIDER="codex",NIB_CODEX_TRANSPORT="sse")

    test_main_retries_idle_attempt=SessionMetrics.test_main_retries_idle_attempt
    test_content_and_request_deadlines=SessionMetrics.test_content_and_request_deadlines
    test_kept_alive_and_delayed_first_body=SessionMetrics.test_kept_alive_and_delayed_first_body
    test_exhausted_retries_fail_clearly=SessionMetrics.test_exhausted_retries_fail_clearly
    test_resume_log_without_max_gap=SessionMetrics.test_resume_log_without_max_gap


if __name__ == "__main__":
    unittest.main(verbosity=2)
