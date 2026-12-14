"""Offline CLI-only attachment tests. All images are generated in a temporary workspace."""
import base64
import hashlib
import json
import os
from pathlib import Path
import struct
import subprocess
import tempfile
import threading
import unittest
import zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from test_provider_protocols import ACCOUNT, KEY, Mock, responses, messages

BIN = Path(os.environ.get("NIB_TEST_BIN", Path(__file__).resolve().parents[2] / "target/debug/nib")).resolve()


def png(color):
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    return (b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(b"\x00" + bytes(color)))
            + chunk(b"IEND", b""))


@unittest.skipUnless(os.name == "posix", "confined attachment storage currently requires Unix")
class UserImages(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="nib-user-images-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.home = self.root / "home"
        self.workspace = self.root / "workspace"
        self.home.mkdir()
        self.workspace.mkdir()
        self.config = self.home / "config.toml"
        self.source = self.workspace / "synthetic shot.png"
        self.data = png((10, 20, 30))
        self.source.write_bytes(self.data)
        self.encoded = base64.b64encode(self.data).decode()
        self.requests = []
        self.first_reply = None
        self.protocol = "chat_completions"
        test = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                test.requests.append((self.path, body))
                if len(test.requests) == 1 and test.first_reply is not None:
                    media, data = test.first_reply
                elif test.protocol == "chat_completions":
                    data = json.dumps({"choices": [{"message": {"role": "assistant", "content": "mock answer"},
                                                    "finish_reason": "stop"}]}).encode()
                    media = "application/json"
                else:
                    events = responses(False) if test.protocol == "responses" else messages(False)
                    data = b"".join(("data: " + json.dumps(e) + "\n\n").encode() for e in events)
                    media = "text/event-stream"
                self.send_response(200)
                self.send_header("Content-Type", media)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, kwargs={"poll_interval": .02}, daemon=True)
        self.thread.start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.thread.join, 3)
        self.addCleanup(self.server.shutdown)
        self.env = {k: os.environ[k] for k in ("PATH", "TMPDIR", "SYSTEMROOT") if k in os.environ}
        self.env.update(HOME=str(self.root), USERPROFILE=str(self.root),
                        NIB_HOME=str(self.home), CODEX_HOME=str(self.root / "codex"),
                        NIB_PROVIDER="site", NIB_API_KEY="synthetic-key", NO_PROXY="127.0.0.1")
        self.configure()

    def configure(self, protocol="chat_completions", vision=True):
        self.protocol = protocol
        self.config.write_text(
            '[providers.site]\nprotocol = "' + protocol + '"\n'
            + f'base_url = "http://127.0.0.1:{self.server.server_port}"\n'
            + 'model = "mock"\ncontext_window = 128000\n'
            + f'vision = {str(vision).lower()}\napi_key_env = "NIB_API_KEY"\n')

    def ask(self, *args, ok=True):
        result = subprocess.run([str(BIN), "ask", "--json", *map(str, args)], cwd=self.workspace,
                                env=self.env, capture_output=True, text=True, timeout=20)
        self.assertEqual(result.returncode == 0, ok, result.stdout + result.stderr)
        events = [json.loads(line) for line in result.stdout.splitlines()]
        if ok:
            self.assertEqual(events[-1]["end"]["text"], "mock answer")
        else:
            self.assertIn("error", events[-1])
        return events

    def log(self, events):
        sid = events[0]["start"]["session_id"]
        return self.home / "sessions" / (sid + ".jsonl")

    def parts(self, index=0):
        body = self.requests[-1][1]
        history = body["input"] if self.protocol == "responses" else body["messages"]
        self.assertTrue(all("images" not in m for m in history))
        return [m["content"] for m in history if m.get("role") == "user"][index]

    def image_part(self):
        url = "data:image/png;base64," + self.encoded
        if self.protocol == "chat_completions":
            return {"type": "image_url", "image_url": {"url": url}}
        if self.protocol == "responses":
            return {"type": "input_image", "image_url": url}
        return {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": self.encoded}}

    def assert_pixels(self, content, count=1):
        self.assertEqual(content[0], {"type": "input_text" if self.protocol == "responses" else "text", "text": "describe"})
        self.assertEqual(len(content), count + 1)
        for part in content[1:]:
            self.assertEqual({k: v for k, v in part.items() if k != "cache_control"}, self.image_part())

    def attach(self):
        events = self.ask("--image", self.source, "describe")
        log = self.log(events)
        rows = [json.loads(line) for line in log.read_text().splitlines()]
        ref = next(m["images"][0] for row in rows for m in row["messages"] if m["role"] == "user")
        return log, rows, ref

    def run_view(self, provider):
        # Only the first request gets a Run. Follow-ups and resumed sessions
        # must obtain their pixels from the tool result, not another view.
        code = f"console.log(await tools.view({{path: {json.dumps(str(self.source))}}}));"
        if provider != "site":
            self.env.update(NIB_PROVIDER=provider, NIB_BASE_URL=f"http://127.0.0.1:{self.server.server_port}")
            self.env[provider.upper() + "_API_KEY"] = KEY
        if provider in ("site", "deepseek"):
            codes = [code, "6 * 7"] if provider == "site" else [code]
            calls = [{"id": f"call_{i}", "type": "function",
                      "function": {"name": "run", "arguments": json.dumps({"code": script})}}
                     for i, script in enumerate(codes, 1)]
            reply = {"choices": [{"message": {"role": "assistant", "tool_calls": calls},
                                  "finish_reason": "tool_calls"}]}
            self.first_reply = "application/json", json.dumps(reply).encode()
            endpoint = "/chat/completions"
        else:
            if provider == "anthropic":
                self.protocol = "anthropic_messages"
                endpoint = "/v1/messages"
                stream = messages(True)
                # Retain the fixture's signed thinking and fragmented tool input.
                first, second = [e["delta"] for e in stream if "partial_json" in e.get("delta", {})]
                args = json.dumps({"code": code})
                first["partial_json"], second["partial_json"] = args[:9], args[9:]
            else:
                self.protocol = "responses"
                endpoint = "/responses"
                stream = responses(True, custom=provider == "openai", code=code)
            self.first_reply = "text/event-stream", b"".join(
                ("data: " + json.dumps(e) + "\n\n").encode() for e in stream)

        events = self.ask("view it")
        self.assertEqual([path for path, _ in self.requests], [endpoint, endpoint])
        self.assertNotIn(self.encoded, json.dumps(self.requests[0]))
        self.assertNotIn(self.encoded, json.dumps(events))
        log = self.log(events)
        history = log.read_text()
        self.assertNotIn(self.encoded, history)
        self.assertNotIn("data:image/", history)
        rows = [json.loads(line) for line in history.splitlines()]
        tool = next(m for row in rows for m in row["messages"] if m.get("tool_call_id") == "call_1")
        self.assertEqual(tool["role"], "tool")
        request = self.requests[1][1]
        if provider == "deepseek":
            self.assertFalse(tool.get("images"))
            self.assertFalse(list(log.with_suffix(".images").glob("*")))
        else:
            self.assertEqual(json.dumps(request).count(self.encoded), 1)
            ref, = tool["images"]
            self.assertEqual((ref["media_type"], ref["width"], ref["height"], ref["bytes"]),
                             ("image/png", 1, 1, len(self.data)))
            stored, = log.with_suffix(".images").iterdir()
            self.assertEqual(Path(ref["path"]), stored)
            self.assertEqual(stored.read_bytes(), self.data)
            self.assertEqual(stored.stat().st_mode & 0o777, 0o600)
        return request, log

    def assert_view_metadata(self, text):
        self.assertIsInstance(text, str)
        self.assertEqual(json.loads(text.splitlines()[0]), {
            "ok": True, "path": str(self.source), "width": 1, "height": 1, "bytes": len(self.data)})

    def test_view_chat_groups_sibling_results_before_image(self):
        request, _ = self.run_view("site")
        assistant, viewed, sibling, follow = request["messages"][-4:]
        self.assertEqual(assistant["role"], "assistant")
        self.assertEqual([c["id"] for c in assistant["tool_calls"]], ["call_1", "call_2"])
        self.assertEqual([(m["role"], m["tool_call_id"]) for m in (viewed, sibling)],
                         [("tool", "call_1"), ("tool", "call_2")])
        self.assert_view_metadata(viewed["content"])
        self.assertIsInstance(sibling["content"], str)
        self.assertIn("42", sibling["content"])
        self.assertEqual(follow["role"], "user")
        self.assertEqual(follow["content"][-1], self.image_part())

    def test_concurrent_view_limit_and_metadata_only_offline_replay(self):
        self.env["NIB_RECORD"] = "on"
        code = """
            const results = await Promise.all(Array.from({length: 6}, () =>
                tools.view({path:"synthetic shot.png"})));
            console.log(results.filter(r => r.ok).length,
                        results.filter(r => r.error === 'at most 4 images per Run').length)
        """
        calls = [{"id": "batch", "type": "function",
                  "function": {"name": "run", "arguments": json.dumps({"code": code})}}]
        reply = {"choices": [{"message": {"role": "assistant", "tool_calls": calls},
                              "finish_reason": "tool_calls"}]}
        self.first_reply = "application/json", json.dumps(reply).encode()
        events = self.ask("batch")
        self.assertEqual(next(e["run_end"]["output"] for e in events if "run_end" in e), "4 2")
        self.assertEqual(json.dumps(self.requests[-1]).count(self.encoded), 4)
        log = self.log(events)
        rows = list(map(json.loads, log.read_text().splitlines()))
        tool, = [m for row in rows for m in row["messages"] if m["role"] == "tool"]
        self.assertEqual(len(tool["images"]), 4)
        sidecar = log.with_suffix(".calls.jsonl").read_text()
        self.assertNotIn(self.encoded, sidecar)
        self.assertTrue(json.loads(sidecar.splitlines()[-1])["meta"]["rust_view_tools"])
        stored, = log.with_suffix(".images").iterdir()
        stored.unlink()
        self.source.unlink()
        replay = subprocess.run([str(BIN), "replay", log.stem, "--all", "--json"],
                                cwd=self.workspace, env=self.env, capture_output=True,
                                text=True, timeout=10)
        self.assertEqual(replay.returncode, 0, replay.stderr)
        report = json.loads(replay.stdout)
        self.assertEqual((report["total"], report["matched"]), (1, 1), report)
        self.assertFalse(stored.exists())
        self.assertEqual(len(self.requests), 2)

    def test_view_openai_responses_tool_output_array(self):
        request, _ = self.run_view("openai")
        result = request["input"][-1]
        self.assertEqual((result["type"], result["call_id"]), ("custom_tool_call_output", "call_1"))
        text, image = result["output"]
        self.assertEqual(text["type"], "input_text")
        self.assert_view_metadata(text["text"])
        self.assertEqual(image, self.image_part())

    def test_view_xai_responses_user_follow_up(self):
        request, _ = self.run_view("xai")
        result, follow = request["input"][-2:]
        self.assertEqual((result["type"], result["call_id"]), ("function_call_output", "call_1"))
        self.assert_view_metadata(result["output"])
        self.assertEqual(follow["role"], "user")
        self.assertEqual(follow["content"][1], self.image_part())

    def test_view_anthropic_nested_result_and_resume(self):
        request, log = self.run_view("anthropic")
        user = request["messages"][-1]
        self.assertEqual(user["role"], "user")
        result, = user["content"]
        self.assertEqual((result["type"], result["tool_use_id"]), ("tool_result", "call_1"))
        self.assertEqual(result["cache_control"], {"type": "ephemeral"})
        text, image = result["content"]
        self.assertEqual(text["type"], "text")
        self.assert_view_metadata(text["text"])
        self.assertEqual(image, self.image_part())

        def resume():
            before = len(self.requests)
            events = self.ask("--resume", log.stem, "again")
            self.assertEqual(len(self.requests), before + 1)
            self.assertNotIn(self.encoded, json.dumps(events))
            self.assertNotIn(self.encoded, log.read_text())
            body = self.requests[before][1]
            nested, = [block for m in body["messages"] if m["role"] == "user"
                       for block in m["content"] if block["type"] == "tool_result"]
            self.assertEqual(nested["tool_use_id"], "call_1")
            return body, nested["content"]

        self.source.unlink()
        _, restored = resume()
        self.assertEqual(restored, [text, image])
        stored, = log.with_suffix(".images").iterdir()
        stored.unlink()
        body, missing = resume()
        self.assertNotIn(self.encoded, json.dumps(body))
        self.assertEqual(missing, [text, {"type": "text", "text": f"[image {self.source} unavailable: file is gone]"}])

    def test_view_without_vision_returns_refusal_not_pixels(self):
        request, _ = self.run_view("deepseek")
        self.assertNotIn(self.encoded, json.dumps(request))
        self.assertNotIn("image_url", json.dumps(request["messages"]))
        result = request["messages"][-1]
        self.assertEqual((result["role"], result["tool_call_id"]), ("tool", "call_1"))
        refusal = json.loads(result["content"].splitlines()[0])
        self.assertFalse(refusal["ok"])
        self.assertIn("does not support image input", refusal["error"])

    def test_wire_and_resume_all_protocols(self):
        for protocol, endpoint in (("chat_completions", "/chat/completions"),
                                   ("responses", "/responses"), ("anthropic_messages", "/v1/messages")):
            with self.subTest(protocol=protocol):
                self.configure(protocol)
                log, _, ref = self.attach()
                self.assertEqual(self.requests[-1][0], endpoint)
                self.assert_pixels(self.parts())
                path = Path(ref["path"])
                self.assertEqual(path.parent, log.with_suffix(".images"))
                self.assertEqual(path.name, hashlib.sha256(self.data).hexdigest()[:32] + ".png")
                self.assertEqual(path.read_bytes(), self.data)
                self.assertEqual(path.stat().st_mode & 0o777, 0o600)
                self.assertEqual(path.parent.stat().st_mode & 0o777, 0o700)
                self.assertEqual((ref["name"], ref["media_type"], ref["width"], ref["height"], ref["bytes"]),
                                 (self.source.name, "image/png", 1, 1, len(self.data)))
                self.assertNotIn(self.encoded, log.read_text())
                self.source.unlink()
                self.ask("--resume", log.stem, "again")
                self.assert_pixels(self.parts())
                path.unlink()
                self.ask("--resume", log.stem, "missing")
                self.assertIn("unavailable: file is gone", self.parts()[1]["text"])
                self.source.write_bytes(self.data)

    def test_explicit_local_file_uri(self):
        source = self.workspace / "shot #1 100%.png"
        source.write_bytes(self.data)
        self.ask(source.as_uri())
        self.assertEqual(self.parts(), source.as_uri())
        log = self.log(self.ask("--image", source.as_uri(), "describe"))
        self.assert_pixels(self.parts())
        self.assertIn(source.name, log.read_text())
        before = len(self.requests)
        for uri in ("file://remote.invalid" + source.as_uri()[7:], source.as_uri() + "?query"):
            self.ask("--image", uri, "describe", ok=False)
        self.assertEqual(len(self.requests), before)

    def codex(self, mode):
        mock = Mock("codex", mode, custom=True)
        self.addCleanup(mock.close)
        self.protocol = "responses"
        self.env.update(NIB_PROVIDER="codex", NIB_CODEX_TRANSPORT="websocket",
                        NIB_CODEX_RUN_TOOL="custom", NIB_MODEL="gpt-6.2-sol",
                        NIB_BASE_URL=f"http://127.0.0.1:{mock.server_port}")
        auth = Path(self.env["CODEX_HOME"]) / "auth.json"
        auth.parent.mkdir(exist_ok=True)
        auth.write_text(json.dumps({"tokens": {"access_token": KEY, "account_id": ACCOUNT}}))
        return mock

    def test_codex_websocket_image_history(self):
        mock = self.codex("normal")
        events = self.ask("--image", self.source, "describe")
        log = self.log(events)
        self.assertNotIn(self.encoded, log.read_text())
        self.assertNotIn(self.encoded, json.dumps(events))
        first, delta = mock.frames
        self.assertNotIn("previous_response_id", first)
        self.assert_pixels(first["input"][-1]["content"])
        self.assertEqual(delta["previous_response_id"], "r1")
        self.assertEqual([v["type"] for v in delta["input"]], ["custom_tool_call_output"])
        self.assertNotIn(self.encoded, json.dumps(delta))

        self.source.unlink()
        self.ask("--resume", log.stem, "again")
        full = mock.frames[-1]
        self.assertNotIn("previous_response_id", full)
        self.assertEqual(full["input"][:len(first["input"])], first["input"])
        tail = full["input"][len(first["input"]):]
        self.assertEqual(tail[0]["encrypted_content"], "opaque-response")
        self.assertEqual(tail[1]["phase"], "commentary")
        self.assertEqual(tail[2]["type"], "custom_tool_call")
        self.assertEqual(tail[3:4], delta["input"])
        self.assertEqual(tail[4]["encrypted_content"], "opaque-response")
        self.assertEqual(tail[5:], [
            {"role": "assistant", "phase": "final_answer", "content": "mock answer"},
            {"role": "user", "content": "again"}])
        self.clear_images(log.stem)
        self.ask("--resume", log.stem, "missing")
        missing = mock.frames[-1]
        self.assertNotIn(self.encoded, json.dumps(missing))
        user = next(v for v in missing["input"] if v.get("role") == "user")
        self.assertIn("unavailable: file is gone", user["content"][1]["text"])
        self.assertEqual(len(mock.handshakes), 3)
        self.assertEqual(mock.posts, [])
        self.assertFalse(mock.errors)

    def test_codex_mixed_image_history_budget(self):
        mock = self.codex("normal")
        # Synthetic headers, deliberately unrelated filenames: type is from bytes.
        samples = [
            ("gif", b"GIF89a\x01\x00\x02\x00"),
            ("jpeg", bytes.fromhex("ffd8 ffc2 000b 08 0001 0002 01011100")),
            ("webp", b"RIFF" + bytes(4) + b"WEBPVP8X" + bytes(14)),
            ("png", self.data),
        ]
        args = []
        expected = []
        for n, (kind, data) in enumerate(samples):
            path = self.workspace / f"fixture-{n}.bin"
            path.write_bytes(data)
            args.extend(["--image", path])
            url = f"data:image/{kind};base64," + base64.b64encode(data).decode()
            expected.append({"type": "input_image", "image_url": url})
        log = self.log(self.ask(*args, "describe"))
        self.assertEqual(mock.frames[0]["input"][-1]["content"][1:], expected)
        self.assertEqual(mock.frames[1]["previous_response_id"], "r1")
        self.ask("--resume", log.stem, "--image", self.source, "describe")
        users = [v["content"] for v in mock.frames[-1]["input"] if v.get("role") == "user"]
        self.assertIn("omitted", users[0][1]["text"])
        self.assertEqual(users[0][2:], expected[1:])
        self.assert_pixels(users[1])
        self.assertEqual(mock.posts, [])
        self.assertFalse(mock.errors)

    def test_codex_image_full_replay(self):
        for mode in ("previous-missing", "unsupported", "fallback-after-step"):
            with self.subTest(mode=mode):
                mock = self.codex(mode)
                log = self.log(self.ask("--image", self.source, "describe"))
                first, second, *rest = mock.frames
                self.assert_pixels(first["input"][-1]["content"])
                if mode != "unsupported":
                    self.assertEqual(second["previous_response_id"], "r1")
                    self.assertNotIn(self.encoded, json.dumps(second))
                if mode == "fallback-after-step":
                    [(path, _, replay)] = mock.posts
                    self.assertEqual(path, "/codex/responses")
                else:
                    self.assertEqual(mock.posts, [])
                    replay = second if mode == "unsupported" else rest[0]
                self.assertNotIn("previous_response_id", replay)
                self.assertEqual(replay["input"][:len(first["input"])], first["input"])
                self.assertEqual(json.dumps(replay).count(self.encoded), 1)
                self.assertEqual(replay["input"][-1]["type"], "custom_tool_call_output")
                self.assertNotIn(self.encoded, log.read_text())
                self.assertFalse(mock.errors)

    def test_fork_resume_cannot_read_parent_image_reference(self):
        parent, rows, ref = self.attach()
        child = parent.with_name("b" * 32 + ".jsonl")
        inherited = rows[0]["messages"] + rows[1]["messages"]
        header = dict(rows[0], messages=inherited, parent_session_id=parent.stem,
                      cache_key=parent.stem,
                      forked_from={"session": parent.stem, "message_count": len(inherited)})
        child.write_text(json.dumps(header) + "\n")
        self.ask("--resume", child.stem, "child")
        self.assertIn("unavailable: file is gone", self.parts()[1]["text"])
        self.assertTrue(Path(ref["path"]).exists())
        self.ask("--resume", parent.stem, "parent")
        self.assert_pixels(self.parts())

    def test_explicit_opt_in_and_limits(self):
        self.ask(str(self.source))
        self.assertEqual(self.parts(), str(self.source))
        before = len(self.requests)
        self.configure(vision=False)
        events = self.ask("--image", self.workspace / "absent.png", "describe", ok=False)
        self.assertIn("no image input", events[-1]["error"]["message"])
        self.assertEqual(len(self.requests), before)
        self.configure()
        bad = self.workspace / "bad.png"
        bad.write_bytes(b"not an image")
        large = self.workspace / "large.png"
        with large.open("wb") as out:
            out.truncate(5 * 1024 * 1024 + 1)
        fifo = self.workspace / "fifo.png"
        os.mkfifo(fifo)
        for source, error in ((bad, "unsupported image"), (large, "larger than 5 MB"),
                              (fifo, "not a regular image file")):
            events = self.ask("--image", source, "describe", ok=False)
            self.assertIn(error, events[-1]["error"]["message"])
        self.ask(*(["--image", str(self.source)] * 5), "describe", ok=False)
        self.assertEqual(len(self.requests), before)

    def test_dedup_and_request_budget(self):
        log = self.log(self.ask(*(["--image", str(self.source)] * 4), "describe"))
        self.assert_pixels(self.parts(), 4)
        self.assertEqual(len(list(log.with_suffix(".images").iterdir())), 1)
        self.ask("--resume", log.stem, "--image", self.source, "describe")
        self.assertIn("omitted", self.parts()[1]["text"])
        self.assert_pixels(self.parts(1))
        self.configure(vision=False)
        self.ask("--resume", log.stem, "no vision")
        self.assertTrue(all("omitted" in p["text"] for p in self.parts()[1:]))
        self.assertNotIn(self.encoded, json.dumps(self.requests[-1]))

    def test_session_quota_failure_and_duplicate(self):
        log, _, ref = self.attach()
        stored = Path(ref["path"])
        filler = stored.parent / "legacy.png"
        # Sparse generated fixture: the quota counts logical bytes, not blocks.
        with filler.open("wb") as out:
            out.write(self.data)
            out.truncate(100 * 1024 * 1024 - len(self.data))
        self.ask("--resume", log.stem, "--image", self.source, "describe")
        before = log.read_bytes()
        requests = len(self.requests)
        other = self.workspace / "other.png"
        other.write_bytes(png((30, 20, 10)))
        events = self.ask("--resume", log.stem, "--image", other, "describe", ok=False)
        self.assertIn("byte quota", events[-1]["error"]["message"])
        self.assertEqual(events[-1]["error"]["steps"], 0)
        self.assertEqual(len(self.requests), requests)
        self.assertEqual(log.read_bytes(), before)
        self.assertEqual(set(stored.parent.iterdir()), {stored, filler})
        self.assertEqual(stored.read_bytes(), self.data)
        self.assertEqual(filler.stat().st_size, 100 * 1024 * 1024 - len(self.data))
        # A different Session has its own quota.
        self.ask("--image", other, "describe")

    def clear_images(self, session, ok=True):
        result = subprocess.run([str(BIN), "images", "clear", session], cwd=self.workspace,
                                env=self.env, capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode == 0, ok, result.stdout + result.stderr)
        return result

    def test_explicit_cleanup_retains_history(self):
        log, _, ref = self.attach()
        other_log, _, other_ref = self.attach()
        directory = Path(ref["path"]).parent
        before = log.read_bytes()
        requests = len(self.requests)
        outside = self.workspace / "outside.png"
        outside.write_bytes(self.data)
        unknown = directory / "unknown.png"
        unknown.symlink_to(outside)
        self.clear_images(log.stem, ok=False)
        unknown.unlink()
        self.clear_images("../workspace", ok=False)
        # The maintenance command needs no provider or credentials.
        self.config.unlink()
        self.env.pop("NIB_API_KEY")
        result = self.clear_images(log.stem)
        self.assertIn("Removed 1 stored images", result.stdout)
        self.assertEqual(list(directory.iterdir()), [])
        self.assertEqual(log.read_bytes(), before)
        self.assertEqual(outside.read_bytes(), self.data)
        self.assertEqual(Path(other_ref["path"]).read_bytes(), self.data)
        self.assertTrue(other_log.exists())
        self.assertEqual(len(self.requests), requests)
        self.assertIn("Removed 0 stored images", self.clear_images(log.stem).stdout)
        self.env["NIB_API_KEY"] = "synthetic-key"
        self.configure()
        self.ask("--resume", log.stem, "missing")
        self.assertIn("unavailable", self.parts()[1]["text"])
        self.ask("--resume", log.stem, "--image", self.source, "describe")
        self.assertEqual(Path(ref["path"]).read_bytes(), self.data)

    def test_confined_references(self):
        log, rows, ref = self.attach()
        stored = Path(ref["path"])
        directory = stored.parent
        outside = self.workspace / stored.name
        outside.write_bytes(self.data)
        original = log.read_text()
        for path in (outside, directory / ".." / ".." / "workspace" / outside.name):
            with self.subTest(path=path):
                ref["path"] = str(path)
                log.write_text("".join(json.dumps(row) + "\n" for row in rows))
                self.ask("--resume", log.stem, "confined")
                self.assertIn("unavailable", self.parts()[1]["text"])
                self.assertNotIn(self.encoded, json.dumps(self.requests[-1]))
        log.write_text(original)
        # Same format, size and dimensions, but different bytes: the hash
        # must also match, not just the reference metadata.
        altered = png((30, 20, 10))
        self.assertEqual(len(altered), len(self.data))
        stored.write_bytes(altered)
        self.ask("--resume", log.stem, "tampered")
        self.assertIn("unavailable", self.parts()[1]["text"])
        stored.unlink()
        for link in (lambda: stored.symlink_to(outside), lambda: os.link(outside, stored)):
            link()
            self.ask("--resume", log.stem, "confined")
            self.assertIn("unavailable", self.parts()[1]["text"])
            stored.unlink()
        directory.rmdir()
        directory.symlink_to(self.workspace, target_is_directory=True)
        self.ask("--resume", log.stem, "confined")
        self.assertIn("unavailable", self.parts()[1]["text"])
        self.ask("--resume", log.stem, "--image", self.source, "describe", ok=False)
        self.assertEqual(outside.read_bytes(), self.data)


if __name__ == "__main__":
    unittest.main()
