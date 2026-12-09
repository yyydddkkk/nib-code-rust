"""Compaction requests over synthetic loopback providers; no real credentials."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time
import unittest
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

BIN = Path(os.environ.get("NIB_TEST_BIN", Path(__file__).resolve().parents[2] / "target/debug/nib")).resolve()
KEY = "synthetic-summary-key"
FAILED = "discarded partial summary"
SUMMARY = "summary complete"
FINAL = "final answer"
PENDING = "pending " + "z" * 500
# Pinned compact.zig budgets one eighth of min(window, conversation).
# Three user/assistant pairs: 8 + 5//3 + 8 + 1400//3 tokens each.
BUDGET = 3 * (8 + 5 // 3 + 8 + 1400 // 3) // 8


def stream(protocol, text, complete=True, prompt_tokens=9):
    if protocol == "chat":
        events = [{"choices": [{"delta": {"content": text}}]}]
        if complete:
            events += [{"choices": [{"delta": {}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": prompt_tokens, "completion_tokens": 3}}, "[DONE]"]
    elif protocol == "anthropic":
        events = [
            {"type": "message_start", "message": {"usage": {"input_tokens": prompt_tokens}}},
            {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}},
            {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}},
        ]
        if complete:
            events += [
                {"type": "content_block_stop", "index": 0},
                {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}},
                {"type": "message_stop"},
            ]
    else:
        item = {"type": "message", "role": "assistant", "phase": "final_answer",
                "content": [{"type": "output_text", "text": text}]}
        events = [
            {"type": "response.output_item.added", "output_index": 0, "item": item},
            {"type": "response.output_text.delta", "output_index": 0, "delta": text},
        ]
        if complete:
            events += [
                {"type": "response.output_item.done", "output_index": 0, "item": item},
                {"type": "response.completed", "response": {"status": "completed", "id": "synthetic-response",
                                                           "usage": {"input_tokens": prompt_tokens, "output_tokens": 3}}},
            ]
    return "".join("data: " + (e if isinstance(e, str) else json.dumps(e)) + "\n\n" for e in events).encode()


@contextmanager
def fixture(provider, model, protocol, failure="partial", reasoning_summary="off"):
    requests = []
    received_at = []
    stop = threading.Event()
    # Meaningful reported context growth, with room for the expanded tool guidance.
    # Keep the exact conversation-based summary budget independent of prompt size.
    replies = [stream(protocol, "x" * 1400,prompt_tokens=n) for n in (400,900,1750)]
    if failure in ("partial", "idle"):
        replies += [stream(protocol, FAILED, complete=False), stream(protocol, SUMMARY)]
    elif failure == "terminal":
        replies += [400]
    replies += [stream(protocol, FINAL)]

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            requests.append((self.path, body))
            received_at.append(time.monotonic())
            if not replies:
                self.send_error(400)
                return
            reply = replies.pop(0)
            if isinstance(reply, int):
                self.send_error(reply)
                return
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            stall = failure == "idle" and len(requests) == 4
            self.send_header("Content-Length", str(len(reply) + int(stall)))
            self.end_headers()
            self.wfile.write(reply)
            if stall:
                self.wfile.flush()
                stop.wait(15)

    with tempfile.TemporaryDirectory(prefix="nib-summary-") as directory, ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        root = Path(directory)
        home, cwd, codex = (root / name for name in ("nib", "workspace", "codex"))
        for path in (home, cwd, codex):
            path.mkdir()
        base = f"http://127.0.0.1:{server.server_port}"
        env = dict(HOME=directory, USERPROFILE=directory, NIB_HOME=str(home), CODEX_HOME=str(codex),
                   NIB_PROVIDER=provider, NIB_MODEL=model, NIB_BASE_URL=base, NIB_CONTEXT_WINDOW="2400",
                   NIB_API_KEY=KEY, OPENAI_API_KEY=KEY, ANTHROPIC_API_KEY=KEY, XAI_API_KEY=KEY,
                   LOCAL_API_KEY=KEY, DEEPSEEK_API_KEY=KEY, NIB_CODEX_TRANSPORT="sse", NIB_REASONING_SUMMARY=reasoning_summary,
                   NO_PROXY="127.0.0.1")
        if failure == "idle":
            env.update(NIB_STREAM_IDLE_TIMEOUT_S="1", NIB_STREAM_CONTENT_TIMEOUT_S="5", NIB_REQUEST_TIMEOUT_S="10")
        if provider == "local":
            (home / "config.toml").write_text(
                '[providers.local]\nprotocol = "chat_completions"\napi_key_env = "LOCAL_API_KEY"\nmax_output = 4096\n'
                f'base_url = "{base}"\nmodel = "{model}"\ncontext_window = 2400\n')
        if provider == "codex":
            (codex / "auth.json").write_text(json.dumps({"tokens": {
                "access_token": KEY, "account_id": "synthetic-account", "refresh_token": "synthetic-refresh"}}))
        thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": .02}, daemon=True)
        thread.start()
        try:
            yield home, cwd, env, requests, replies, received_at
        finally:
            stop.set()
            server.shutdown()
            thread.join()


class ProviderSummary(unittest.TestCase):
    def ask(self, cwd, env, *args):
        result = subprocess.run([str(BIN), "ask", "--json", "--effort", "high", *args],
                                cwd=cwd, env=env, capture_output=True, text=True, timeout=20)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotIn(KEY, result.stdout + result.stderr)
        events = [json.loads(line) for line in result.stdout.splitlines()]
        self.assertIn("end", events[-1])
        return events

    def seed_and_compact(self, home, cwd, env):
        for i in range(3):
            self.ask(cwd, env, *(["-c"] if i else []), "prior")
        events = self.ask(cwd, env, "-c", PENDING)
        path = home / "sessions" / (events[0]["start"]["session_id"] + ".jsonl")
        records = [json.loads(line) for line in path.read_text().splitlines()]
        return events, records

    def assert_wire(self, provider, model, protocol, summary, continued, reasoning_summary):
        self.assertNotIn("tools", summary)
        self.assertNotIn("tool_choice", summary)
        self.assertTrue(summary["stream"])
        self.assertTrue(continued["tools"])
        if protocol == "chat":
            self.assertEqual(summary["max_tokens"], BUDGET)
            self.assertEqual(continued["reasoning_effort"], "high")
            if provider == "local":
                self.assertNotIn("thinking", summary)
                self.assertEqual(summary["reasoning_effort"], "none")
                self.assertEqual(continued["max_tokens"], 4096)
            else:
                self.assertEqual(summary["thinking"], {"type": "disabled"})
                self.assertNotIn("reasoning_effort", summary)
                self.assertEqual(continued["thinking"], {"type": "enabled"})
            self.assertEqual(continued["messages"][-1]["content"], PENDING)
        elif protocol == "anthropic":
            # The pinned encoder applies its 1024-token minimum even to summaries.
            self.assertEqual(summary["max_tokens"], 1024)
            if model == "claude-sonnet-5-5":
                self.assertEqual(summary["thinking"]["type"], "adaptive")
                self.assertEqual(summary["output_config"], {"effort": "low"})
                self.assertEqual(summary["messages"][-1]["output_config"], {"effort": "low"})
                self.assertEqual(continued["messages"][-1]["output_config"], {"effort": "high"})
                self.assertTrue(any(m.get("output_config") == {"effort": "high"}
                                    for m in summary["messages"][:-1]))
            else:
                self.assertEqual(summary["thinking"], {"type": "disabled"})
                self.assertNotIn("output_config", summary)
                self.assertFalse(any("output_config" in m for m in summary["messages"]))
                self.assertEqual(continued["thinking"], {"type": "enabled", "budget_tokens": 16384})
            users = [m for m in continued["messages"] if m["role"] == "user"]
            self.assertEqual(users[-1]["content"][-1]["text"], PENDING)
        else:
            self.assertNotIn("max_output_tokens", summary)
            self.assertNotIn("max_tokens", summary)
            self.assertEqual(summary["input"][-1]["role"], "user")
            opaque=[{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"x"*1400}]}]
            budget=3*(8+5//3+8+len(json.dumps(opaque,separators=(",",":"),ensure_ascii=False).encode())//3)//8
            self.assertTrue(summary["input"][-1]["content"].endswith(f"\nKeep the summary within {budget} tokens."))
            self.assertNotIn("Keep the summary within", json.dumps(summary["input"][:-1]))
            self.assertEqual(continued["input"][-1]["content"], PENDING)
            expected = {} if provider == "xai" else {"effort": "low" if model == "gpt-6.2-sol" else "none"}
            if reasoning_summary == "auto":
                expected["summary"] = "auto"
            self.assertEqual(summary.get("reasoning", {}), expected)
            self.assertEqual(continued["reasoning"], {"effort": "high", **({"summary": "auto"} if reasoning_summary == "auto" else {})})
            self.assertFalse(summary["store"])
            self.assertEqual(summary["include"], ["reasoning.encrypted_content"])
            self.assertEqual(summary["prompt_cache_key"], continued["prompt_cache_key"])
        self.assertNotIn("Keep the summary within", json.dumps(continued))

    def test_resumed_fork_uses_parent_cache_route_and_reset_uses_new_identity(self):
        with fixture("codex", "gpt-6.2-sol", "responses") as (home, cwd, env, requests, replies, _):
            directory = home / "sessions"
            directory.mkdir()
            child, parent = "b" * 32, "a" * 32
            path = directory / (child + ".jsonl")
            header = {"from": 0, "cwd": str(cwd), "provider": "codex", "model": "gpt-6.2-sol",
                      "parent_session_id": parent, "cache_key": parent,
                      "forked_from": {"session": parent, "message_count": 2},
                      "messages": [{"role": "system", "content": "frozen"},
                                   {"role": "user", "content": "inherited"}]}
            path.write_text(json.dumps(header) + "\n")
            replies[:] = [stream("responses", FINAL)] * 3
            self.ask(cwd, env, "--resume", child, "child first")
            self.ask(cwd, env, "--resume", child, "child again")
            self.assertEqual([body["prompt_cache_key"] for _, body in requests], [parent, parent])
            result = subprocess.run([str(BIN), "--resume", child], cwd=cwd, env=env,
                                    input="/new\nfresh\n/quit\n", text=True,
                                    capture_output=True, timeout=20)
            self.assertEqual(result.returncode, 0, result.stderr)
            fresh, = set(directory.glob("*.jsonl")) - {path}
            self.assertEqual(requests[-1][1]["prompt_cache_key"], fresh.stem)
            self.assertEqual(json.loads(path.read_text().splitlines()[0]), header)

    def test_summary_retries_without_committing_failed_text(self):
        for provider, model, protocol, reasoning_summary in [
            ("chat_completions", "mock", "chat", "off"),
            ("deepseek", "deepseek-v4-flash", "chat", "off"),
            ("local", "local-model", "chat", "off"),
            ("anthropic", "claude-3-7-sonnet", "anthropic", "off"),
            ("anthropic", "claude-sonnet-5-5", "anthropic", "off"),
            ("openai", "gpt-6.2-sol", "responses", "auto"),
            ("openai", "gpt-6.1-terra", "responses", "off"),
            ("xai", "grok-4", "responses", "off"),
            ("codex", "gpt-6.2-sol", "responses", "off"),
        ]:
            with self.subTest(provider=provider, model=model), fixture(provider, model, protocol, reasoning_summary=reasoning_summary) as (home, cwd, env, requests, replies, _):
                events, records = self.seed_and_compact(home, cwd, env)
                self.assertEqual(len(requests), 6, requests)
                self.assertFalse(replies)
                self.assertEqual(requests[3], requests[4])
                self.assert_wire(provider, model, protocol, requests[4][1], requests[5][1], reasoning_summary)
                self.assertTrue(any("compacted context:" in e.get("notice", "") for e in events), events)
                self.assertNotIn(FAILED, json.dumps([events, records, requests]))
                self.assertNotIn(SUMMARY, json.dumps(events))
                self.assertIn("Earlier session summary:\\n" + SUMMARY, json.dumps(requests[5][1]))
                self.assertTrue(any(m.get("content", "") == "Earlier session summary:\n" + SUMMARY
                                    for r in records for m in r["messages"]))
                self.assertEqual(events[-1]["end"]["text"], FINAL)
                self.assertEqual(events[-1]["end"]["steps"], 1)
                self.assertEqual(events[-1]["end"]["usage"]["prompt_tokens"], 18)
                self.assertEqual(events[-1]["end"]["usage"]["completion_tokens"], 6)
                self.assertFalse(any("run_start" in e for e in events))

    def test_summary_retries_after_idle_with_buffered_text(self):
        for provider, model, protocol in [("chat_completions", "mock", "chat"), ("codex", "gpt-6.2-sol", "responses")]:
            with self.subTest(provider=provider), fixture(provider, model, protocol, failure="idle") as (home, cwd, env, requests, replies, received_at):
                events, records = self.seed_and_compact(home, cwd, env)
                self.assertEqual(len(requests), 6)
                self.assertFalse(replies)
                self.assertEqual(requests[3], requests[4])
                self.assertLess(received_at[4] - received_at[3], 4)
                self.assertNotIn(FAILED, json.dumps([events, records, requests]))
                self.assertTrue(any("compacted context:" in e.get("notice", "") for e in events))
                self.assertTrue(any(m.get("content", "") == "Earlier session summary:\n" + SUMMARY
                                    for r in records for m in r["messages"]))
                self.assertEqual(events[-1]["end"]["text"], FINAL)

    def test_terminal_summary_failure_does_not_retry_or_replace_history(self):
        with fixture("chat_completions", "mock", "chat", failure="terminal") as (home, cwd, env, requests, replies, _):
            events, records = self.seed_and_compact(home, cwd, env)
            self.assertEqual(len(requests), 5)
            self.assertFalse(replies)
            self.assertNotIn("tools", requests[3][1])
            self.assertTrue(requests[4][1]["tools"])
            self.assertTrue(any("automatic compaction failed" in e.get("notice", "") for e in events))
            self.assertNotIn("Earlier session summary:", json.dumps(records))
            self.assertEqual(sum(m.get("content") == "x" * 1400 for r in records for m in r["messages"]), 3)
            self.assertEqual(requests[4][1]["messages"][-1]["content"], PENDING)
            self.assertEqual(events[-1]["end"]["text"], FINAL)

    def test_second_compaction_updates_existing_summary(self):
        with fixture("chat_completions","mock","chat") as (home,cwd,env,requests,replies,_):
            events,records=self.seed_and_compact(home,cwd,env)
            self.assertIn("Earlier session summary:\\n"+SUMMARY,json.dumps(records))
            replies.extend(stream("chat","new"*450,prompt_tokens=n) for n in (400,900,1750))
            replies.extend([stream("chat","updated handoff"),stream("chat",FINAL)])
            for _ in range(3):self.ask(cwd,env,"-c","newer history")
            events=self.ask(cwd,env,"-c",PENDING)
            self.assertFalse(replies)
            summary,continued=[body for _,body in requests[-2:]]
            self.assertNotIn("tools",summary)
            self.assertIn("Earlier session summary:\\n"+SUMMARY,json.dumps(summary))
            self.assertIn("If an Earlier session summary is present, update it",json.dumps(summary))
            self.assertIn("Earlier session summary:\\nupdated handoff",json.dumps(continued))
            self.assertNotIn("Earlier session summary:\\n"+SUMMARY,json.dumps(continued))
            self.assertEqual(events[-1]["end"]["text"],FINAL)


if __name__ == "__main__":
    unittest.main()
