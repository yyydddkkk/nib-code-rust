"""Offline black-box tests for the first Rust Session loop."""
import json
import os
from pathlib import Path
import subprocess
import threading
import tempfile
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

BIN = Path(os.environ.get("NIB_TEST_BIN", Path(__file__).resolve().parents[1] / "target/debug/nib")).resolve()


def answer(text):
    return {"choices": [{"message": {"role": "assistant", "content": text}, "finish_reason": "stop"}]}


def run_call(code):
    return {"choices": [{"message": {"role": "assistant", "content": None, "tool_calls": [{"id": "run-1", "type": "function", "function": {"name": "run", "arguments": json.dumps({"code": code})}}]}, "finish_reason": "tool_calls"}]}


def chat_wire(messages):
    # Zig openai.requestBody omits null optional fields, even when a legacy
    # record explicitly stores null content. Keep the record fixture intact.
    return [{k: v for k, v in m.items() if k not in ("step_effort","continuation","legacy_reasoning") and not (k == "content" and v is None)}
            if m["role"] == "assistant" else {k:v for k,v in m.items() if k not in ("run_ok","executed_source","tool_summary","run_cwd","run_changed_files")} for m in messages]


class LoopTest(unittest.TestCase):
    def setUp(self):
        self.requests = []
        self.replies = []
        test = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                test.requests.append((self.path, self.headers.get("Authorization"), json.loads(self.rfile.read(int(self.headers["Content-Length"])))))
                if not test.replies:
                    self.send_error(500)
                    return
                reply = test.replies.pop(0)
                if callable(reply):
                    reply=reply()
                if isinstance(reply, int):
                    self.send_error(reply)
                    return
                data = json.dumps(reply).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        temporary = tempfile.TemporaryDirectory(prefix="nib-loop-")
        self.addCleanup(temporary.cleanup)
        self.tmp = Path(temporary.name).resolve()
        self.cwd = self.tmp / "cwd"
        self.cwd.mkdir()
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(("NIB_", "OPENAI_", "CODEX_", "DEEPSEEK_", "ANTHROPIC_"))}
        self.env.update(HOME=str(self.tmp), USERPROFILE=str(self.tmp), NIB_HOME=str(self.tmp / "nib"),
                        NIB_BASE_URL=f"http://127.0.0.1:{self.server.server_port}/v1", NIB_MODEL="mock",
                        NIB_API_KEY="test-only", NO_PROXY="127.0.0.1")

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()

    def invoke(self, *args, text=None):
        return subprocess.run([str(BIN), *args], input=text, text=True, capture_output=True, env=self.env, cwd=self.cwd, timeout=30)

    def test_run_and_final_answer(self):
        self.replies.extend([run_call("console.log('计算'); 6 * 7"), answer("The answer is 42.")])
        result = self.invoke("ask", "Calculate 6 times 7")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "The answer is 42.\n")
        self.assertIn("计算", result.stderr)
        self.assertEqual(len(self.requests), 2)
        path, auth, request = self.requests[0]
        self.assertEqual(path, "/v1/chat/completions")
        self.assertEqual(auth, "Bearer test-only")
        self.assertEqual(request["model"], "mock")
        self.assertEqual(request["tools"][0]["function"]["name"], "run")
        history = self.requests[1][2]["messages"]
        self.assertEqual([m["role"] for m in history], ["system", "user", "assistant", "tool"])
        self.assertNotIn("content", history[2])
        self.assertEqual(history[-1]["tool_call_id"], "run-1")
        self.assertEqual(history[-1]["content"], "计算\nresult: 42")

    def test_error_result_reaches_model(self):
        self.replies.extend([run_call("throw new Error('failure')"), answer("Run failed.")])
        result = self.invoke("ask", "Try a computation")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Error: failure", self.requests[-1][2]["messages"][-1]["content"])
        self.assertIn("[Run script failed.", self.requests[-1][2]["messages"][-1]["content"])

    def test_interactive_context_reset_and_failure(self):
        # The failed Step now exhausts the provider's five retry attempts.
        self.replies.extend([answer("one"), *([503] * 5), answer("three"), answer("four")])
        result = self.invoke(text="first\nsecond\nthird\n/new\nfourth\n/quit\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "one\nthree\nfour\n")
        self.assertIn("503", result.stderr)
        self.assertEqual(len(self.requests), 8)
        for retry in self.requests[1:6]:
            self.assertEqual([m["content"] for m in retry[2]["messages"][1:]], ["first", "one", "second"])
        third = self.requests[6][2]["messages"]
        self.assertEqual([m["content"] for m in third[1:]], ["first", "one", "third"])
        self.assertEqual(len(self.requests[7][2]["messages"]), 2)


if __name__ == "__main__":
    unittest.main()
