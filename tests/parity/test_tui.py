"""Offline TUI PTY cases with an isolated home and a gated local provider."""
import base64
import contextlib
import re
import signal
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from tui_screen import screen

BIN = Path(os.environ.get("NIB_TEST_BIN", Path(__file__).resolve().parents[2] / "target/debug/nib")).resolve()
if os.name == "posix":
    import fcntl
    import pty
    import select
    import struct
    import termios


class Terminal:
    def __init__(self, root, env, args=()):
        self.root, self.env = root, env
        self.master, self.slave = pty.openpty()
        self.size(120, 32)
        self.before = termios.tcgetattr(self.slave)
        self.child = subprocess.Popen([str(BIN), *args], cwd=root, env=env, stdin=self.slave,
                                      stdout=self.slave, stderr=self.slave)
        self.data = bytearray()
        self.width, self.height = 120, 32

    def size(self, width, height):
        self.width, self.height = width, height
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ, struct.pack("HHHH", height, width, 0, 0))

    def send(self, text):
        pending = memoryview(text.encode())
        while pending:
            pending = pending[os.write(self.master, pending):]

    def read(self):
        while select.select([self.master], [], [], 0)[0]:
            try:
                self.data.extend(os.read(self.master, 65536))
            except OSError:
                break
        return bytes(self.data)

    def rows(self):
        # Rendering uses synchronized updates. A single PTY read may end
        # mid-frame; a real terminal displays the last complete frame.
        data = self.read()
        marker = b"\x1b[?2026l"
        end = data.rfind(marker)
        return screen(data[:end + len(marker)] if end >= 0 else b"", self.width, self.height)

    def wait(self, predicate, message):
        until = time.monotonic() + 5
        while time.monotonic() < until:
            if predicate():
                return
            if self.child.poll() is not None:
                break
            time.sleep(.02)
        raise AssertionError(f"{message}: {self.child.poll()}\n" + "\n".join(self.rows()) + repr(self.data[-1000:]))

    def shown(self, text):
        return any(text in row for row in self.rows())

    def expect(self, text):
        self.wait(lambda: self.shown(text), text)

    @contextlib.contextmanager
    def resume(self, *args):
        self.quit()
        resumed = Terminal(self.root, self.env, args)
        try:
            resumed.expect("Ask about this project")
            yield resumed
        finally:
            resumed.close()

    def wait_exit(self):
        # A real terminal consumes the final frame continuously. A PTY fixture
        # must do the same or the renderer can block on a full output buffer.
        deadline = time.monotonic() + 5
        while self.child.poll() is None and time.monotonic() < deadline:
            self.read()
            time.sleep(.01)
        self.child.wait(timeout=max(0, deadline - time.monotonic()))

    def quit(self):
        if self.child.poll() is None:
            self.send("/quit\r")
            self.wait_exit()

    def close(self):
        try:
            if self.child.poll() is None:
                self.child.terminate()
            try:
                self.wait_exit()
            except subprocess.TimeoutExpired:
                self.child.kill()
                self.child.wait(timeout=5)
                raise
        finally:
            os.close(self.master)
            os.close(self.slave)


@contextlib.contextmanager
def fixture(replies, configured=False, routes=None, vision=None, fresh_login=False, delivery=None, step_limit=None):
    requests = []
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass
        def do_POST(self):
            if routes is not None:
                routes.append((self.path, self.headers.get("Authorization")))
            self.body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            requests.append(self.body)
            reply = replies.pop(0)
            if callable(reply):
                reply(self)
            else:
                self.respond(reply)

        def respond(self, reply):
            raw = json.dumps(reply).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    with tempfile.TemporaryDirectory(prefix="nib-tui-") as tmp:
        root = Path(tmp) / "project"
        root.mkdir()
        # Plugin registry records require canonical paths (macOS /var is an alias).
        home = Path(tmp).resolve() / "home"
        home.mkdir()
        env = {k: os.environ[k] for k in ("PATH", "TMPDIR", "LANG", "LC_ALL", "SYSTEMROOT") if k in os.environ}
        env.update(HOME=str(home), XDG_CONFIG_HOME=str(home), NIB_HOME=str(home / '.nib'),
                   CODEX_HOME=str(home / '.codex'), NIB_BASE_URL=f"http://127.0.0.1:{server.server_port}/v1",
                   NIB_MODEL="mock-view-model", NIB_API_KEY="test-only", NO_PROXY="127.0.0.1",
                   TERM="xterm-256color", TERM_PROGRAM="Apple_Terminal")
        if fresh_login:
            endpoint = env.pop("NIB_BASE_URL")
            if fresh_login != "pristine":
                nib_home = Path(env["NIB_HOME"])
                nib_home.mkdir()
                if fresh_login == "reuse":
                    env.pop("CODEX_HOME")
                    (nib_home / "config.toml").write_text(
                        '[codex]\ntransport = "sse"\n'
                        f'base_url = "{endpoint}"\n')
                    codex = home / ".codex"
                    codex.mkdir()
                    (codex / "auth.json").write_text(json.dumps({"tokens": {
                        "access_token": "fixture-codex-access", "account_id": "fixture-codex-account",
                        "refresh_token": "fixture-codex-refresh"}}))
                else:
                    (nib_home / "config.toml").write_text(
                        '[deepseek]\nmodel = "deepseek-flash"\n'
                        f'base_url = "{endpoint}"\n')
            env.pop("NIB_MODEL")
            env.pop("NIB_API_KEY")
        if configured:
            nib_home = Path(env["NIB_HOME"])
            nib_home.mkdir()
            (nib_home / "config.toml").write_text(
                '# preserved configuration\nprovider = "deepseek"\neffort = "high"\n'
                '[deepseek]\nmodel = "deepseek-v4-pro"\n'
                f'base_url = "{env["NIB_BASE_URL"]}"\n'
            )
            (nib_home / "auth.json").write_text(json.dumps({"keys": {"deepseek": "stored-test-only"}}))
            env.pop("NIB_BASE_URL")
            env.pop("NIB_API_KEY")
            env.pop("DEEPSEEK_API_KEY", None)
            env.update(NIB_PROVIDER="deepseek", NIB_MODEL="deepseek-flash",
                       NIB_REASONING_EFFORT="low")
        if vision is not None:
            nib_home = Path(env["NIB_HOME"])
            nib_home.mkdir(exist_ok=True)
            (nib_home / "config.toml").write_text(
                '[providers.site]\nprotocol = "chat_completions"\n'
                f'base_url = "{env.pop("NIB_BASE_URL")}"\n'
                'model = "mock-view-model"\ncontext_window = 128000\n'
                f'vision = {str(vision).lower()}\napi_key_env = "NIB_API_KEY"\n')
            env["NIB_PROVIDER"] = "site"
        if delivery:
            env["NIB_TUNE"] = f"delivery={delivery}"
        if step_limit:
            env["NIB_MAX_STEPS"] = str(step_limit)
        terminal = Terminal(root, env)
        try:
            if fresh_login:
                terminal.wait(lambda: b"Choose a service" in terminal.read(), "first-run guide")
            else:
                terminal.expect("Ask about this project")
            yield terminal, root, requests
        finally:
            terminal.close()
            server.shutdown()
            server.server_close()
            thread.join()


def run(code, ident):
    return {"choices": [{"message": {"role": "assistant", "tool_calls": [
        {"id": ident, "type": "function", "function": {"name": "run", "arguments": json.dumps({"code": code})}}]},
        "finish_reason": "tool_calls"}]}


def answer(text):
    return {"choices": [{"message": {"role": "assistant", "content": text}, "finish_reason": "stop"}]}


def mouse(button, col, row, release=False):
    return f"\x1b[<{button};{col+1};{row+1}{'m' if release else 'M'}"


@unittest.skipUnless(os.name == "posix", "PTY fixtures require POSIX; Windows native runner pending")
class TuiTest(unittest.TestCase):
    def assert_restored_terminal(self, t):
        t.wait_exit()
        self.assertEqual(t.child.returncode, 0)
        self.assertEqual(termios.tcgetattr(t.slave), t.before)
        for marker in (b"\x1b[?1049l", b"\x1b[?2004l", b"\x1b[?1000l", b"\x1b[?25h"):
            self.assertIn(marker, t.read())

    def test_first_run_login_guides_into_tui_without_echoing_key(self):
        key = "synthetic-first-run-key"
        routes = []
        with fixture([answer("configured answer")], fresh_login=True, routes=routes) as (t, _, requests):
            home = Path(t.env["NIB_HOME"])
            self.assertIn(b"Not signed in", t.read())
            self.assertIn(b"browser sign-in unavailable in this build", t.read())
            self.assertFalse((home / "auth.json").exists())
            self.assertFalse((home / "sessions").exists())
            self.assertEqual(requests, [])
            t.send("invalid-service\r")
            t.wait(lambda: b"Unknown service" in t.read(), "invalid choice reprompts")
            t.send("codex\r")
            t.wait(lambda: b"Codex browser sign-in is unavailable" in t.read(), "unsupported OAuth reprompts")
            t.send("deepseek\r")
            t.wait(lambda: b"DeepSeek API key:" in t.read(), "private key prompt")
            self.assertFalse(termios.tcgetattr(t.slave)[3] & termios.ECHO)
            t.send(key + "\r")
            t.expect("Ask about this project")
            self.assertNotIn(key.encode(), t.read())
            self.assertEqual(json.loads((home / "auth.json").read_text())["keys"], {"deepseek": key})
            self.assertEqual((home / "auth.json").stat().st_mode & 0o777, 0o600)
            self.assertIn('provider = "deepseek"', (home / "config.toml").read_text())
            self.assertNotIn(key, (home / "config.toml").read_text())
            self.assertEqual(requests, [])
            t.send("hello\r")
            t.expect("configured answer")
            self.assertEqual(len(requests), 1)
            self.assertEqual(routes, [("/v1/chat/completions", "Bearer " + key)])
            t.quit()
            self.assert_restored_terminal(t)
            self.assertNotIn(key.encode(), t.read())
            # Restart with the saved credential: no guide or extra request.
            resumed = Terminal(t.root, t.env)
            try:
                resumed.expect("Ask about this project")
                self.assertNotIn(b"Not signed in", resumed.read())
                self.assertEqual(len(requests), 1)
                resumed.quit()
                self.assert_restored_terminal(resumed)
            finally:
                resumed.close()

    def test_first_run_reuses_codex_cli_only_after_consent(self):
        from test_provider_protocols import responses
        routes = []
        def reply(handler):
            handler.send_response(200)
            handler.send_header("Content-Type", "text/event-stream")
            handler.end_headers()
            for event in responses(False, True):
                handler.wfile.write(("data: " + json.dumps(event) + "\n\n").encode())
            handler.wfile.flush()

        with fixture([reply], fresh_login="reuse", routes=routes) as (t, _, requests):
            nib = Path(t.env["NIB_HOME"])
            cli_auth = Path(t.env["HOME"]) / ".codex/auth.json"
            original = cli_auth.read_bytes()
            config_before = (nib / "config.toml").read_bytes()
            self.assertIn(b"reuse existing Codex CLI login", t.read())
            self.assertFalse((nib / "sessions").exists())
            t.send("codex\r")
            t.wait(lambda: b"Read existing login without copying tokens?" in t.read(), "consent prompt")
            t.send("n\r")
            t.wait(lambda: t.read().count(b"Service (name or number") >= 2, "decline reprompts")
            self.assertEqual((nib / "config.toml").read_bytes(), config_before)
            self.assertFalse((nib / "auth.json").exists())
            t.send("codex\r")
            t.wait(lambda: t.read().count(b"Read existing login without copying tokens?") >= 2, "second consent prompt")
            t.send("y\r")
            t.expect("Ask about this project")
            self.assertIn('reuse_codex_cli = true', (nib / "config.toml").read_text())
            self.assertIn('provider = "codex"', (nib / "config.toml").read_text())
            self.assertFalse((nib / "auth.json").exists())
            self.assertEqual(cli_auth.read_bytes(), original)
            self.assertEqual(requests, [])
            self.assertNotIn(b"fixture-codex-access", t.read())
            t.send("hello\r")
            t.expect("mock answer")
            self.assertEqual(routes, [("/v1/codex/responses", "Bearer fixture-codex-access")])
            self.assertEqual(cli_auth.read_bytes(), original)
            t.quit()
            self.assert_restored_terminal(t)
            # Subsequent startup reuses the saved reference without copying tokens.
            restarted = Terminal(t.root, t.env)
            try:
                restarted.expect("Ask about this project")
                self.assertNotIn(b"Not signed in", restarted.read())
                restarted.quit()
                self.assert_restored_terminal(restarted)
            finally:
                restarted.close()
            # An explicit CODEX_HOME always overrides the saved default preference.
            empty = Path(t.env["HOME"]) / "empty-codex"
            empty.mkdir()
            overridden = Terminal(t.root, {**t.env, "CODEX_HOME": str(empty)})
            try:
                overridden.wait(lambda: b"Choose a service" in overridden.read(), "explicit empty store")
                overridden.send("\r")
                overridden.wait_exit()
                self.assertEqual(overridden.child.returncode, 0)
                self.assertEqual(cli_auth.read_bytes(), original)
                self.assertEqual(len(requests), 1)
            finally:
                overridden.close()

    def test_first_run_cancel_never_creates_credentials_or_session(self):
        for cancel_at in ("menu", "key", "signal"):
            with self.subTest(cancel_at=cancel_at), fixture([], fresh_login="pristine") as (t, _, requests):
                home = Path(t.env["NIB_HOME"])
                self.assertFalse(home.exists())
                if cancel_at != "menu":
                    t.send("deepseek\r")
                    t.wait(lambda: b"DeepSeek API key:" in t.read(), "private key prompt")
                if cancel_at == "signal":
                    t.child.send_signal(signal.SIGINT)
                else:
                    t.send("\r")
                t.wait_exit()
                self.assertEqual(t.child.returncode, 0)
                self.assertEqual(termios.tcgetattr(t.slave), t.before)
                self.assertFalse((home / "auth.json").exists())
                self.assertFalse((home / "sessions").exists())
                self.assertFalse(home.exists())
                self.assertEqual(requests, [])

    def test_inline_skill_accepts_before_send_and_expands_on_submit(self):
        with fixture([answer("review complete")]) as (t, root, requests):
            skill = root / ".nib/skills/review/SKILL.md"
            skill.parent.mkdir(parents=True)
            skill.write_text("---\ndescription: Review a change\n---\nREVIEW-BODY")
            # Rust freezes expansion inventory at Session creation.
            t.send("/new\r")
            t.expect("new session ")
            t.send("check this $re")
            t.expect("Review a change")
            t.send("\r")
            t.expect("check this $review ")
            self.assertEqual(requests, [])
            t.send("now\r")
            t.expect("review complete")
            request, = requests
            prompt = request["messages"][-1]["content"]
            self.assertTrue(prompt.startswith("check this $review now"), prompt)
            self.assertIn("REVIEW-BODY", prompt)
            self.assertFalse((Path(t.env["NIB_HOME"]) / "config.toml").exists())

    def test_inline_skill_at_cursor_preserves_utf8_draft_and_suffix(self):
        with fixture([]) as (t, root, requests):
            skill = root / ".nib/skills/review/SKILL.md"
            skill.parent.mkdir(parents=True)
            skill.write_text("---\ndescription: Review a change\n---\n")
            t.send("café $RE後")
            t.expect("café $RE後")
            self.assertFalse(t.shown("Review a change"))
            t.send("\x1b[D")
            t.expect("Review a change")
            t.send("\x1b")
            t.wait(lambda: not t.shown("Review a change"), "dismiss completion")
            t.expect("café $RE後")
            t.send("\x1b[D\x1b[C\tici")
            t.expect("café $review ici後")
            self.assertEqual(requests, [])

    def test_inline_and_slash_skill_menus_scroll_without_enabling(self):
        with fixture([]) as (t, root, requests):
            for i in range(14):
                skill = root / f".nib/skills/task-{i:02}/SKILL.md"
                skill.parent.mkdir(parents=True)
                skill.write_text(f"---\ndescription: Task number {i:02}\n---\n")
            for opening, accept in [("$", "\t"), ("\x15/skills\r", "\r")]:
                t.send(opening)
                t.expect("Task number 00")
                self.assertFalse(t.shown("Task number 13"))
                t.send("\x1b[A")
                t.expect("Task number 13")
                t.send("\x1b[B")
                t.expect("Task number 00")
                t.send("\x1b[B" * 13)
                t.expect("Task number 13")
                self.assertFalse(t.shown("Task number 00"))
                t.send(accept)
                t.expect("$task-13 ")
                self.assertFalse(t.shown("Task number 13"))
                self.assertFalse((Path(t.env["NIB_HOME"]) / "config.toml").exists())
                self.assertEqual(requests, [])

    def test_native_skills_filter_insert_and_persist_only_for_new_sessions(self):
        with fixture([], vision=False) as (t, root, requests):
            home = Path(t.env["NIB_HOME"])
            config = home / "config.toml"
            initial, = (home / "sessions").glob("*.jsonl")
            frozen = initial.read_bytes()
            t.send("/skills\r")
            t.expect("No skills found.")

            def skill(directory, metadata):
                directory.mkdir(parents=True)
                (directory / "SKILL.md").write_text(
                    f"---\n{metadata}\n---\nprivate-skill-body\n")

            skill(home / "skills/review", "description: shadowed")
            skill(root / ".nib/skills/local", "name: review\ndescription: Review changes")
            skill(home / "skills/manual", "description: Manual\ndisable-model-invocation: true")
            skill(root / ".agents/skills/broken", "name: broken")
            before = config.read_text() + (
                "[skills]\nreview = false # retain\ngone = true\n[plugins]\nprior = false\n")
            config.write_text(before)
            t.send("/skills list\r")
            t.expect("usage: /skills [on|off <name>]")
            t.send("/skills on broken\r")
            t.expect("skill not found: broken")
            t.send("/skills on manual\r")
            t.expect("skill disables model invocation: manual")
            t.send("/skills\r")
            t.expect("/skills · 1/3 on · Space toggle · Enter insert · New sessions")
            t.expect("[ ] manual  $NIB_HOME/skills · model invocation disabled")
            t.expect("[ ] review  .nib/skills · Review changes")
            t.expect("[✓] gone  missing")
            t.send("MAN \t")
            t.expect("$manual ")
            self.assertEqual(config.read_text(), before)
            t.send("\x15/skills\rgone\r")
            t.expect("skill not found: gone")
            t.send(" ")
            t.expect("No matches")
            t.send("\x1b")
            t.wait(lambda: not t.shown("Space toggle"), "dismiss skills menu")
            t.send("/skills\rVIE ")
            t.expect("[✓] review")
            self.assertFalse(t.shown("[ ] manual"))
            enabled = before.replace("gone = true", "gone = false").replace(
                "review = false", "review = true")
            self.assertEqual(config.read_text(), enabled)
            t.send("\r")
            t.expect("$review ")
            self.assertEqual(initial.read_bytes(), frozen)
            t.send("\x15/new\r")
            t.expect("new session ")
            current, = set((home / "sessions").glob("*.jsonl")) - {initial}
            snapshot = current.read_bytes()
            self.assertEqual(json.loads(snapshot.splitlines()[0])["extensions"]["indexed"], ["review"])
            t.send("/skills off review\r")
            t.expect("review: off · Applies to new sessions.")
            t.send("/skills on review\r")
            t.expect("review: on · Applies to new sessions.")
            t.send("/skills off review\r")
            t.expect("review: off · Applies to new sessions.")
            self.assertEqual(current.read_bytes(), snapshot)
            with t.resume() as restarted:
                fresh, = set((home / "sessions").glob("*.jsonl")) - {initial, current}
                self.assertEqual(json.loads(fresh.read_text().splitlines()[0])["extensions"]["indexed"], [])
                restarted.send("/skills\r")
                restarted.expect("/skills · 0/2 on")
                restarted.send("\x1b")
                restarted.wait(lambda: not restarted.shown("Space toggle"), "dismiss skills menu")
            self.assertNotIn(b"private-skill-body", t.read())
            self.assertEqual(requests, [])

    def test_local_extension_switches_only_change_new_sessions(self):
        with fixture([], vision=False) as (t, root, requests):
            home = Path(t.env["NIB_HOME"])
            config = home / "config.toml"
            initial, = (home / "sessions").glob("*.jsonl")
            frozen = initial.read_bytes()
            t.send("/mcp\r")
            t.expect("No MCP servers configured.")
            t.send("/plugins\r")
            t.expect("No plugins installed.")

            config.write_text(config.read_text() + '# keep\n[plugins]\nprior = false\n# retained\n'
                              '[mcp]\nalpha = false # unchanged\n'
                              '[mcp.beta]\ncommand = "never-run-beta"\n'
                              'args = ["private-fixture-argument"]\n'
                              '[mcp.alpha]\ncommand = "never-run-alpha"\n')
            source = root.resolve() / "sample"
            manifest = source / ".claude-plugin" / "plugin.json"
            manifest.parent.mkdir(parents=True)
            manifest.write_text(json.dumps({"name": "demo", "hooks": {}}))
            subprocess.run([str(BIN), "plugin", "install", str(source)], cwd=root,
                           env=t.env, check=True, capture_output=True, timeout=10)
            before = config.read_bytes()
            self.assertIn(b"prior = false\n# retained\ndemo = false\n[mcp]", before)
            t.send("/plugins on missing\r")
            t.expect("missing: FileNotFound")
            t.send("/mcp on missing\r")
            t.expect("MCP server not found: missing")
            t.send("/plugins on demo extra\r")
            t.expect("usage: /plugins [on|off <name>]")
            t.send("/mcp list\r")
            t.expect("usage: /mcp [on|off <id>]")
            self.assertEqual(config.read_bytes(), before)

            t.send("/mcp\r")
            t.expect("/mcp · 0/2 on · Space toggle · Applies to new sessions")
            t.expect("[ ] alpha")
            rows = "\n".join(t.rows())
            self.assertLess(rows.index("[ ] beta"), rows.index("[ ] alpha"))
            t.send("BET ")
            t.expect("[✓] beta")
            self.assertIn("beta = true", config.read_text())
            self.assertFalse(t.shown("[ ] alpha"))
            t.send("\r")
            t.expect("[ ] beta")
            self.assertIn("beta = false", config.read_text())
            t.send("\x1b")
            t.wait(lambda: not t.shown("Space toggle"), "dismiss MCP menu")
            t.send("/mcp on beta\r")
            t.expect("beta: on · Applies to new sessions.")
            t.send("/plugins\r")
            t.expect("[ ] demo")
            t.expect("0 skills · 0 commands · 0 MCP servers · Unsupported: hooks")
            t.send(" ")
            t.expect("/plugins · 1/1 on")
            t.expect("demo · on · Unsupported: hooks · Applies to new sessions.")
            t.send("\x1b")
            t.wait(lambda: not t.shown("Space toggle"), "dismiss plugins menu")
            self.assertIn("demo = true", config.read_text())
            self.assertIn("beta = true", config.read_text())
            self.assertIn("alpha = false # unchanged", config.read_text())
            self.assertEqual(initial.read_bytes(), frozen)

            t.send("/new\r")
            t.expect("new session ")
            current, = set((home / "sessions").glob("*.jsonl")) - {initial}
            header = json.loads(current.read_text().splitlines()[0])
            self.assertEqual([s["id"] for s in header["extensions"]["servers"]], ["beta"])
            self.assertEqual([p["name"] for p in header["extensions"]["enabled_plugins"]], ["demo"])
            t.send("/plugins off demo\r")
            t.expect("demo · off")
            t.expect("Unsupported: hooks")
            t.send("/mcp off beta\r")
            t.expect("beta: off · Applies to new sessions.")
            self.assertIn("demo = false", config.read_text())
            self.assertIn("beta = false", config.read_text())
            self.assertEqual(json.loads(current.read_text().splitlines()[0]), header)

            # Restart without a resume ID: a fresh process must read both off
            # switches from disk, not inherit the old menu or Session snapshot.
            with t.resume() as restarted:
                fresh, = set((home / "sessions").glob("*.jsonl")) - {initial, current}
                snapshot = json.loads(fresh.read_text().splitlines()[0])["extensions"]
                self.assertEqual(snapshot["servers"], [])
                self.assertEqual(snapshot["enabled_plugins"], [])
                restarted.send("/mcp\r")
                restarted.expect("/mcp · 0/2 on")
                restarted.expect("[ ] beta")
                restarted.send("\x1b")
                restarted.wait(lambda: not restarted.shown("Space toggle"), "dismiss MCP menu")
                restarted.send("/plugins\r")
                restarted.expect("/plugins · 0/1 on")
                restarted.expect("[ ] demo")
                restarted.send("\x1b")
                restarted.wait(lambda: not restarted.shown("Space toggle"), "dismiss plugins menu")
                self.assertNotIn(b"private-fixture-argument", restarted.read())
                self.assertNotIn(b"never-run", restarted.read())
            self.assertNotIn(b"private-fixture-argument", t.read())
            self.assertNotIn(b"never-run", t.read())
            self.assertEqual(requests, [])

    def test_unavailable_plugin_can_only_be_disabled(self):
        with fixture([]) as (t, _, requests):
            home = Path(t.env["NIB_HOME"])
            config = home / "config.toml"
            config.write_text("[plugins]\nbroken = true\n")
            record = home / "plugins" / "installed" / "broken"
            record.parent.mkdir(parents=True, exist_ok=True)
            record.write_text("not-a-store-path")
            t.send("/plugins\r")
            t.expect("[✓] broken")
            t.expect("unavailable: InvalidPluginPath")
            t.send("\r")
            t.expect("[ ] broken")
            t.send(" \x1b")
            t.wait(lambda: not t.shown("Space toggle"), "dismiss broken plugin menu")
            t.send("/plugins on broken\r")
            t.expect("broken: InvalidPluginPath")
            self.assertEqual(config.read_text(), "[plugins]\nbroken = false\n")
            self.assertEqual(requests, [])

    def test_local_model_catalog_is_read_only(self):
        with fixture([]) as (t, _, requests):
            home = Path(t.env["NIB_HOME"])
            def snapshot():
                return {p.relative_to(home): p.read_bytes() for p in home.rglob('*') if p.is_file()}
            before = snapshot()
            t.send("/model\r")
            t.expect("Local catalog · Enter for details")
            t.expect("codex/gpt-6.2-sol")
            t.send("gpt-6.1-t")
            t.expect("openai/gpt-6.1-terra")
            t.expect("codex/gpt-6.1-terra")
            t.send("\x1b[B\t")
            t.expect("/model openai/gpt-6.1-terra")
            self.assertFalse(t.shown("active model unchanged"))
            t.send("\r")
            t.expect("Local catalog · active model unchanged")
            t.expect("Context: 1050000 tokens")
            t.expect("Reasoning can be disabled")
            t.send("\x1b")
            t.wait(lambda: not t.shown("active model unchanged"), "catalog details dismissed")
            t.send("/model unknown\r")
            t.expect("No matching catalog models")
            t.send("\x1b")
            t.wait(lambda: not t.shown("No matching catalog models"), "catalog dismissed")
            t.send("\r")
            t.expect("No matching catalog models")
            t.send("\x15\x1b[200~/model deepseek/deepseek-v4\x1b[201~\r")
            t.expect("deepseek/deepseek-v4-pro")
            t.send("\r")
            t.expect("Context: 1000000 tokens")
            self.assertTrue(t.shown("mock-view-model"))
            self.assertEqual(snapshot(), before)
            self.assertEqual(requests, [])
            t.send("\x1b")
            t.wait(lambda: not t.shown("active model unchanged"), "details dismissed")
            t.send("\x04")
            self.assert_restored_terminal(t)
            self.assertEqual(snapshot(), before)
            self.assertEqual(requests, [])

    def test_interjections_reach_next_step_in_one_turn(self):
        for delivery in ("user", "tool"):
            with self.subTest(delivery=delivery):
                release = threading.Event()

                def gated(h):
                    if release.wait(12):
                        h.respond(answer("run-result"))

                start = run('console.log((await tools.llm({prompt:"gate"})).text)', "gate")
                try:
                    with fixture([start, gated, answer("turn complete"), answer("resumed")],
                                 delivery=delivery) as (t, _, requests):
                        log, = (Path(t.env["NIB_HOME"]) / "sessions").glob("*.jsonl")
                        t.send("initial\r")
                        t.wait(lambda: len(requests) == 2, "Run blocked on local query")
                        t.send("one 中\rtwo\runsubmitted")
                        t.expect("2 queued")
                        self.assertEqual(len(requests), 2)
                        release.set()
                        t.expect("turn complete")
                        t.wait(lambda: not t.shown("· turn "), "Turn committed")
                        self.assertEqual(len(requests), 3)
                        self.assertFalse(t.shown("· queued"))
                        self.assertIn("unsubmitted", t.rows()[-2])
                        wire = requests[-1]["messages"]
                        rows = list(map(json.loads, log.read_text().splitlines()))
                        steps = [r for r in rows if "turn_step" in r]
                        self.assertEqual([r["turn_step"] for r in steps], [1, 2])
                        self.assertEqual(steps[0]["output_bytes"], len("run-result"))
                        self.assertEqual(steps[1]["output_bytes"], 0)
                        inserted = [m["content"] for r in rows for m in r.get("messages", [])
                                    if m.get("interjection")]
                        self.assertFalse(any("interjection" in m for m in wire))
                        if delivery == "user":
                            self.assertEqual(inserted, ["one 中", "two"])
                            self.assertEqual([m["role"] for m in wire[-3:]], ["tool", "user", "user"])
                            self.assertEqual([m["content"] for m in wire[-3:]], ["run-result", *inserted])
                        else:
                            self.assertEqual(inserted, [])
                            self.assertEqual(wire[-1]["role"], "tool")
                            self.assertEqual(wire[-1]["content"], "run-result\n\n[user message]\none 中\n\n[user message]\ntwo")
                            self.assertEqual(steps[0]["run_results"][0]["output"], "run-result")
                        t.send("\x15")  # Clear the deliberately preserved draft before /quit.
                        with t.resume("--resume", log.stem) as resumed:
                            resumed.send("again\r")
                            resumed.expect("resumed")
                            self.assertEqual(requests[-1]["messages"][:-2], wire)
                finally:
                    release.set()

    def test_interjection_at_step_limit_returns_to_draft(self):
        release = threading.Event()

        def gated(h):
            if release.wait(12):
                h.respond(answer("last result"))

        try:
            with fixture([run('await tools.llm({prompt:"gate"})', "gate"), gated],
                         delivery="tool", step_limit=1) as (t, _, requests):
                t.send("initial\r")
                t.wait(lambda: len(requests) == 2, "last Step parked")
                t.send("later\rdraft")
                t.expect("1 queued")
                release.set()
                t.expect("1 queued message returned to input")
                self.assertEqual([r.strip(" │") for r in t.rows()[-4:-1]], ["later", "", "draft"])
                self.assertEqual(len(requests), 2)
                log, = (Path(t.env["NIB_HOME"]) / "sessions").glob("*.jsonl")
                self.assertNotIn("later", log.read_text().splitlines()[-1])
        finally:
            release.set()

    def test_background_wait_handoff_accepts_interjection_before_child_completion(self):
        first, second = threading.Event(), threading.Event()

        def concurrent(h):
            if h.body.get("tools"):
                h.respond(answer("provisional-handoff"))
                return
            prompt = h.body["messages"][-1]["content"]
            gate = first if "alpha-child" in prompt else second
            if gate.wait(15):
                h.respond(answer("worker complete"))

        start = run('await tools.agent({prompt:"alpha-child",background:true});'
                    'await tools.agent({prompt:"beta-child",background:true})', "pair")
        replies = [start, concurrent, concurrent, concurrent, answer("early-answer"),
                   answer("followup complete")]
        try:
            with fixture(replies) as (t, _, requests):
                t.send("start pair\r")
                t.wait(lambda: len(requests) == 4, "both children and parent requested")
                t.expect("Waiting for a1 ·")
                t.expect("2 background tasks")
                t.expect("agent a1 · working")
                t.expect("agent a2 · working")
                t.send("followup\rdraft remains")
                # A new Step starts while both children are still parked.
                t.wait(lambda: len(requests) == 5, "wait interrupted by queued input")
                self.assertEqual(requests[4]["messages"][-1], {"role":"user", "content":"followup"})
                t.wait(lambda: not t.shown("· queued"), "interjection acknowledged")
                first.set()
                t.expect("Waiting for a2 ·")
                t.expect("1 background task")
                self.assertFalse(t.shown("agent a1 · working"))
                self.assertTrue(t.shown("agent a2 · working"))
                self.assertFalse(t.shown("followup · queued"))
                self.assertIn("draft remains", t.rows()[-2])
                self.assertEqual(len(requests), 5)
                second.set()
                t.expect("followup complete")
                self.assertEqual(len(requests), 6)
                self.assertNotIn(b"early-answer", t.read())
                self.assertEqual(sum(m.get("content") == "followup" for m in requests[-1]["messages"]), 1)
                log, = [p for p in (Path(t.env["NIB_HOME"]) / "sessions").glob("*.jsonl")
                        if "parent_session_id" not in json.loads(p.read_text().splitlines()[0])]
                rows = list(map(json.loads, log.read_text().splitlines()))
                self.assertEqual([r["turn_step"] for r in rows if "turn_step" in r], [1,2,3,4])
                self.assertEqual([m["content"] for r in rows for m in r["messages"] if m.get("interjection")], ["followup"])
                self.assertNotIn(b"provisional-handoff", t.read())
                self.assertFalse(t.shown("· working"))
                self.assertFalse(t.shown("· queued"))
        finally:
            first.set()
            second.set()

    def test_background_wait_and_queued_draft(self):
        for cancel in (False, True):
            with self.subTest(cancel=cancel):
                self.check_background_queue(cancel)

    def check_background_queue(self, cancel):
        child = threading.Event()
        provisional = threading.Event()

        def concurrent(h):
            # Parent and child may arrive in either order.
            if h.body.get("tools"):
                if provisional.wait(15) and not cancel:
                    h.respond(answer("unverified-answer"))
            elif child.wait(15) and not cancel:
                h.respond(answer("child-result"))

        start = run('await tools.agent({prompt:"child fixture",background:true})', "bg")
        replies = [start, concurrent, concurrent, answer("verified-result"), answer("queued-result")]
        try:
            with fixture(replies) as (t, _, requests):
                t.send("start task\r")
                t.wait(lambda: len(requests) == 3, "parent and child parked")
                t.expect("agent a1 · working")
                t.expect("Waiting for model · turn")
                t.expect("1 background task")
                t.send("later message\rstill editing")
                t.expect("later message · queued")
                self.assertIn("still editing", t.rows()[-2])
                self.assertEqual(len(requests), 3)
                if cancel:
                    t.send("\x1b")
                    t.expect("1 queued message returned to input")
                    self.assertEqual([row.strip(" │") for row in t.rows()[-4:-1]],
                                     ["later message", "", "still editing"])
                    self.assertEqual(len(requests), 3)
                else:
                    provisional.set()
                    t.wait(lambda: len(requests) == 4, "interjection reaches waiting Turn")
                    t.expect("Waiting for a1 ·")
                    t.expect("Waiting.")
                    self.assertEqual(requests[3]["messages"][-1]["content"], "later message")
                    child.set()
                    t.expect("queued-result")
                    self.assertNotIn(b"verified-result", t.read())
                    self.assertIn("still editing", t.rows()[-2])
                    self.assertEqual(len(requests), 5)
                    self.assertEqual(sum(m.get("content") == "later message" for m in requests[4]["messages"]), 1)
                    self.assertIn("child-result", json.dumps(requests[4]["messages"]))
                self.assertNotIn(b"unverified-answer", t.read())
                for stale in ("· working", "· queued", "Waiting for a1", "1 background task"):
                    self.assertFalse(t.shown(stale))
                self.assertEqual(sum("later message" in row for row in t.rows()), 1)
        finally:
            child.set()
            provisional.set()

    def test_success_batches_queued_paste_and_preserves_draft(self):
        release = threading.Event()

        def parked(handler):
            release.wait(10)
            handler.respond(answer("first complete"))

        payload = "中文 paste\n" * 6 + "tail"
        try:
            with fixture([parked, answer("batch complete"), answer("draft complete")]) as (t, _, requests):
                t.send("active prompt\r")
                t.wait(lambda: len(requests) == 1, "first request parked")
                t.send("first queued\r\x1b[200~" + payload + "\x1b[201~\rlast queued\rlive draft\x1b[D")
                t.expect("3 queued")
                t.expect("live draft")
                self.assertEqual(len(requests), 1)
                release.set()
                t.expect("batch complete")
                t.wait(lambda: not t.shown("· turn "), "batched Turn ended")
                self.assertEqual(len(requests), 2)
                self.assertEqual(requests[1]["messages"][-1]["content"],
                                 "first queued\n\n" + payload + "\n\nlast queued")
                self.assertFalse(t.shown("· queued"))
                t.send("!\r")
                t.expect("draft complete")
                self.assertEqual(len(requests), 3)
                self.assertEqual(requests[2]["messages"][-1]["content"], "live draf!t")
        finally:
            release.set()

    def test_failure_restores_queue_and_pasted_draft_until_enter(self):
        release = threading.Event()

        def fail(handler):
            release.wait(10)
            handler.send_error(400, "Rejected prompt")

        draft = "draft line\n" * 6 + "draft end"
        try:
            with fixture([fail, answer("retry complete")]) as (t, _, requests):
                t.send("active prompt\r")
                t.wait(lambda: len(requests) == 1, "first request parked")
                t.send("one\rtwo\r\x1b[200~" + draft + "\x1b[201~")
                t.expect("2 queued")
                t.expect("[Pasted #1")
                self.assertEqual(len(requests), 1)
                release.set()
                t.expect("2 queued messages returned to input")
                t.send("!")
                t.expect("draft end!")
                self.assertEqual(len(requests), 1)
                t.send("\r")
                t.expect("retry complete")
                self.assertEqual(len(requests), 2)
                self.assertEqual(requests[1]["messages"][-1]["content"], "one\n\ntwo\n\n" + draft + "!")
        finally:
            release.set()

    def test_escape_restores_pastes_when_turn_succeeds(self):
        release = threading.Event()

        def parked(handler):
            release.wait(10)
            handler.respond(answer("Committed despite Escape"))

        queued = "queued 中文\n" * 6 + "paste tail"
        draft = "draft line\n" * 6 + "draft end"
        try:
            with fixture([parked, answer("Explicit retry received")]) as (t, _, requests):
                log, = (Path(t.env["NIB_HOME"]) / "sessions").glob("*.jsonl")
                t.send("active prompt\r")
                t.wait(lambda: len(requests) == 1, "first request parked")
                t.send("first queued\r\x1b[200~" + queued + "\x1b[201~\r")
                t.send("live \x1b[200~" + draft + "\x1b[201~")
                t.expect("2 queued")
                t.expect("live [Pasted #1")

                # Hold the UI in draw with a frame larger than the PTY buffer.
                # Input is polled after draw, before the next worker event drain.
                # Queue Escape, then let the worker commit while output is blocked.
                t.size(8000, 8)
                t.child.send_signal(signal.SIGWINCH)

                def wide_frame_started():
                    if select.select([t.master], [], [], 0)[0]:
                        t.data.extend(os.read(t.master, 1024))
                    return ("─" * 200).encode() in t.data

                t.wait(wide_frame_started, "wide frame started")
                t.send("\x1b")
                release.set()
                t.wait(lambda: b"Committed despite Escape" in log.read_bytes(), "successful Step committed")
                t.size(120, 32)
                t.expect("2 queued messages returned to input")
                t.expect("Committed despite Escape")
                t.send("!")
                t.expect("draft end!")
                self.assertEqual(len(requests), 1)
                t.send("\r")
                t.expect("Explicit retry received")
                self.assertEqual(len(requests), 2)
                self.assertEqual(requests[1]["messages"][-2]["content"], "Committed despite Escape")
                self.assertEqual(requests[1]["messages"][-1]["content"],
                                 "first queued\n\n" + queued + "\n\nlive " + draft + "!")
        finally:
            release.set()

    def test_escape_restores_queue_before_draft_until_explicit_enter(self):
        release = threading.Event()

        def parked(_):
            release.wait(10)

        try:
            with fixture([parked, answer("Resubmission received")]) as (t, _, requests):
                t.send("active prompt\r")
                t.wait(lambda: len(requests) == 1, "first request parked")
                t.send("first queued\rsecond queued\rlive draft\x1b[D")
                t.expect("2 queued")
                t.expect("live draft")
                t.send("\x1b")
                t.expect("2 queued messages returned to input")
                rows = t.rows()[-6:-1]
                self.assertEqual([row.strip(" │") for row in rows],
                                 ["first queued", "", "second queued", "", "live draft"])
                t.send("!")
                t.expect("live draft!")
                self.assertEqual(len(requests), 1)
                t.send("\r")
                t.expect("Resubmission received")
                self.assertEqual(len(requests), 2)
                self.assertEqual(requests[1]["messages"][-1]["content"],
                                 "first queued\n\nsecond queued\n\nlive draft!")
        finally:
            release.set()

    def test_model_catalog_during_turn_does_not_cancel_or_queue(self):
        release = threading.Event()

        def gated(h):
            if not release.wait(10):
                return
            raw = json.dumps(answer("Original turn completed")).encode()
            h.send_response(200)
            h.send_header("Content-Type", "application/json")
            h.send_header("Content-Length", str(len(raw)))
            h.end_headers()
            h.wfile.write(raw)

        try:
            with fixture([gated]) as (t, _, requests):
                t.send("Original prompt\r")
                t.wait(lambda: len(requests) == 1, "original request parked")
                t.send("/model xai/grok-4.6\r")
                t.expect("Local catalog · active model unchanged")
                t.expect("xai/grok-4.6")
                t.send("\r")
                t.expect("retry when idle")
                t.send("\x1b")
                t.wait(lambda: not t.shown("retry when idle"), "details dismissed")
                t.expect("Waiting for model")
                t.send("/effort high\r")
                t.expect("retry when idle")
                t.send("\x1b")
                t.wait(lambda: not t.shown("retry when idle"), "effort panel dismissed")
                self.assertEqual(len(requests), 1)
                release.set()
                t.expect("Original turn completed")
                t.wait(lambda: not t.shown("Generating response") and not t.shown("Waiting for model"), "Turn ended")
                t.send("\x04")
                self.assert_restored_terminal(t)
                self.assertEqual(len(requests), 1)
                self.assertEqual(requests[0]["model"], "mock-view-model")
        finally:
            release.set()

    def test_model_switch_is_durable_at_idle_and_retains_context(self):
        first = answer("First answer")
        first["choices"][0]["message"]["reasoning_content"] = "synthetic original reasoning"
        with fixture([first, answer("Second answer"), answer("Third answer")], configured=True) as (t, _, requests):
            home = Path(t.env["NIB_HOME"])
            config = (home / "config.toml").read_bytes()
            auth = (home / "auth.json").read_bytes()
            log, = (home / "sessions").glob("*.jsonl")
            header = log.read_bytes().splitlines()[0]
            t.send("First prompt\r")
            t.expect("First answer")
            t.wait(lambda: len(log.read_bytes().splitlines()) == 2, "first Step committed")
            t.wait(lambda: not t.shown("Generating response") and not t.shown("Waiting for model"), "first Turn ended")
            before = log.read_bytes()
            t.send("/model deepseek/deepseek-v4-pro\r")
            t.expect("Enter select")
            self.assertEqual(log.read_bytes(), before)
            self.assertEqual(len(requests), 1)
            t.send("\r")
            t.expect("Selected model · deepseek/deepseek-v4-pro")
            checkpoint = log.read_bytes().splitlines()
            self.assertEqual(checkpoint[:2], before.splitlines())
            row = json.loads(checkpoint[-1])
            self.assertEqual((row["from"], row["messages"], row["model"]), (3, [], "deepseek-v4-pro"))
            self.assertEqual(len(requests), 1)
            # Resume immediately, before any Step on the new model. NIB_MODEL
            # still overrides startup defaults but not this Session identity.
            with t.resume("--resume", log.stem) as resumed:
                resumed.expect("deepseek/deepseek-v4-pro · low")
                resumed.expect("First answer")
                resumed.send("Second prompt\r")
                resumed.expect("Second answer")
                resumed.wait(lambda: len(log.read_bytes().splitlines()) == 4, "second Step committed")
                self.assertEqual(requests[1]["model"], "deepseek-v4-pro")
                self.assertEqual(requests[1]["reasoning_effort"], "low")
                self.assertEqual(requests[1]["messages"][0], requests[0]["messages"][0])
                self.assertEqual(requests[1]["messages"][2]["content"], "First answer")
                self.assertEqual(requests[1]["messages"][2]["reasoning_content"], "synthetic original reasoning")
                resumed.wait(lambda: not resumed.shown("Generating response") and not resumed.shown("Waiting for model"), "second Turn ended")
                resumed.send("/model deepseek/deepseek-flash\r")
                resumed.expect("Enter select")
                resumed.send("\r")
                resumed.expect("Selected model · deepseek/deepseek-flash")
                resumed.send("Third prompt\r")
                resumed.expect("Third answer")
                resumed.wait(lambda: len(log.read_bytes().splitlines()) == 6, "third Step committed")
                self.assertEqual(requests[2]["model"], "deepseek-flash")
                self.assertEqual(requests[2]["messages"][2]["reasoning_content"], "synthetic original reasoning")
                self.assertEqual(requests[2]["messages"][4]["content"], "Second answer")
                resumed.wait(lambda: not resumed.shown("Generating response") and not resumed.shown("Waiting for model"), "third Turn ended")
                resumed.send("\x04")
                self.assert_restored_terminal(resumed)
            self.assertEqual(log.read_bytes().splitlines()[0], header)
            self.assertEqual(list((home / "sessions").glob("*.jsonl")), [log])
            self.assertEqual((home / "config.toml").read_bytes(), config)
            self.assertEqual((home / "auth.json").read_bytes(), auth)

    def test_explicit_endpoint_model_selection_before_first_turn(self):
        with fixture([answer("Custom model answer")]) as (t, _, requests):
            home = Path(t.env["NIB_HOME"])
            log, = (home / "sessions").glob("*.jsonl")
            original = log.read_bytes()
            t.send("/model chat_completions/mock-selected\r")
            t.expect("Enter select")
            t.send("\r")
            t.expect("Selected model · chat_completions/mock-selected")
            self.assertEqual(requests, [])
            header, checkpoint = log.read_bytes().splitlines()
            self.assertEqual(header, original.rstrip(b"\n"))
            row = json.loads(checkpoint)
            self.assertEqual((row["from"], row["model"]), (0, "mock-selected"))
            self.assertEqual([message["role"] for message in row["messages"]], ["system"])
            with t.resume("--resume", log.stem) as resumed:
                resumed.expect("chat_completions/mock-selected")
                resumed.send("Explicit first prompt\r")
                resumed.expect("Custom model answer")
                self.assertEqual(requests[0]["model"], "mock-selected")
                # The answer can render before Turn completion; Ctrl+D only exits when idle.
                resumed.wait(lambda: len(log.read_bytes().splitlines()) == 3, "first Step committed")
                resumed.wait(lambda: not resumed.shown("Generating response") and
                             not resumed.shown("Waiting for model"), "first Turn ended")
                resumed.send("\x04")
                self.assert_restored_terminal(resumed)
            self.assertFalse((home / "config.toml").exists())
            self.assertFalse((home / "auth.json").exists())

    def test_model_switch_unavailable_leaves_old_provider_and_log(self):
        with fixture([answer("Still original")], configured=True) as (t, _, requests):
            home = Path(t.env["NIB_HOME"])
            log, = (home / "sessions").glob("*.jsonl")
            before = log.read_bytes()

            def select(model, failure):
                t.send(f"/model {model}\r")
                t.expect("Enter select")
                t.send("\r")
                t.expect(failure)
                self.assertEqual(log.read_bytes(), before)
                self.assertEqual(requests, [])
                self.assertTrue(t.shown("deepseek/deepseek-flash · low"))

            select("deepseek/not-in-catalog", "Unknown model context window")
            cli_name = "nib-rust" if BIN.name == "nib-rust" else "nib"
            select("openai/gpt-6.1-terra", f"openai/gpt-6.1-terra: No provider · run {cli_name} login")
            # Remove only the synthetic stored key. Existing provider remains
            # usable; preparing a replacement must fail before committing.
            (home / "auth.json").unlink()
            select("deepseek/deepseek-v4-pro", f"deepseek/deepseek-v4-pro: No provider · run {cli_name} login")
            t.send("Still using first provider\r")
            t.expect("Still original")
            # Answer text can render before End; Ctrl+D exits only when idle.
            t.wait(lambda: not t.shown("· turn "), "original provider Turn ended")
            self.assertEqual(requests[0]["model"], "deepseek-flash")
            t.send("\x04")
            self.assert_restored_terminal(t)

    def test_cross_service_switch_starts_fresh_and_resumes_each_identity(self):
        first = answer("Original service answer")
        first["choices"][0]["message"]["reasoning_content"] = "opaque original reasoning"
        routes = []
        with fixture([first, answer("Other service answer"), answer("Original resumed"),
                      answer("Other resumed")], configured=True, routes=routes) as (t, _, requests):
            home = Path(t.env["NIB_HOME"])
            config = home / "config.toml"
            # A distinct configured service on the same synthetic HTTP server.
            base = re.search(r'base_url = "([^"]+)"', config.read_text())[1]
            with config.open("a") as fp:
                fp.write('\n[providers.second]\nprotocol = "chat_completions"\n'
                         f'base_url = "{base}/second"\nmodel = "gpt-local"\n'
                         'context_window = 128000\n')
            config_before = config.read_bytes()
            auth = home / "auth.json"
            auth.write_text(json.dumps({"keys": {"deepseek": "stored-test-only", "second": "other-test-only"}}))
            auth_before = auth.read_bytes()
            old, = (home / "sessions").glob("*.jsonl")
            t.send("Original service prompt\r")
            t.expect("Original service answer")
            t.wait(lambda: len(old.read_bytes().splitlines()) == 2, "original committed")
            t.wait(lambda: not t.shown("· turn "), "idle before provider selection")
            before = old.read_bytes()
            t.send("/model second/gpt-local\r")
            t.expect("Enter select")
            self.assertEqual(list((home / "sessions").glob("*.jsonl")), [old])
            t.send("\r")
            t.expect("Selected model · second/gpt-local · low · new Session")
            self.assertFalse(t.shown("Original service answer"))
            self.assertEqual(len(requests), 1)
            new, = set((home / "sessions").glob("*.jsonl")) - {old}
            self.assertEqual(old.read_bytes(), before)
            header = json.loads(new.read_bytes().splitlines()[0])
            self.assertEqual((header["provider"],header["custom_provider"], header["model"], header["profile"]),
                             ("custom","second", "gpt-local", "codex"))
            self.assertEqual(len(header["messages"]), 1)
            t.send("Other service prompt\r")
            t.expect("Other service answer")
            self.assertEqual(requests[1]["model"], "gpt-local")
            self.assertEqual(len(requests[1]["messages"]), 2)
            self.assertNotIn("opaque original reasoning", json.dumps(requests[1]))
            t.env.update(NIB_BASE_URL=base, NIB_CONTEXT_WINDOW="1000000")
            with t.resume("--resume", old.stem) as r:
                r.expect("deepseek/deepseek-flash · low")
                r.expect("Original service answer")
                r.send("Original resume prompt\r")
                r.expect("Original resumed")
                self.assertEqual(requests[2]["model"], "deepseek-flash")
                self.assertEqual(requests[2]["messages"][2]["reasoning_content"], "opaque original reasoning")
                with r.resume("--resume", new.stem) as n:
                    n.expect("second/gpt-local · low")
                    n.expect("Other service answer")
                    n.send("Other resume prompt\r")
                    n.expect("Other resumed")
                    self.assertEqual(requests[3]["model"], "gpt-local")
                    self.assertEqual(requests[3]["messages"][2]["content"], "Other service answer")
                    self.assertNotIn("Original service", json.dumps(requests[3]))
            self.assertEqual(routes, [("/v1/chat/completions", "Bearer stored-test-only"),
                                      ("/v1/second/chat/completions", "Bearer other-test-only"),
                                      ("/v1/chat/completions", "Bearer stored-test-only"),
                                      ("/v1/second/chat/completions", "Bearer other-test-only")])
            self.assertEqual(config.read_bytes(), config_before)
            self.assertEqual((home / "auth.json").read_bytes(), auth_before)

    def test_resume_switches_live_service_and_restores_history_and_recall(self):
        routes = []
        with fixture([answer("First service answer"), answer("Second service answer"),
                      answer("First continued"), answer("Second continued")],
                     configured=True, routes=routes) as (t, _, requests):
            home = Path(t.env["NIB_HOME"])
            config = home / "config.toml"
            base = re.search(r'base_url = "([^"]+)"', config.read_text())[1]
            with config.open("a") as fp:
                fp.write('\n[providers.second]\nprotocol = "chat_completions"\n'
                         f'base_url = "{base}/second"\nmodel = "gpt-local"\n'
                         'context_window = 128000\n')
            auth = home / "auth.json"
            auth.write_text(json.dumps({"keys": {"deepseek": "stored-test-only", "second": "other-test-only"}}))
            config_before, auth_before = config.read_bytes(), auth.read_bytes()
            old, = (home / "sessions").glob("*.jsonl")

            def idle(answer_text):
                t.expect(answer_text)
                t.wait(lambda: not t.shown("Generating response") and not t.shown("Waiting for model"), "Turn ended")

            t.send("First service prompt\r")
            idle("First service answer")
            t.send("/model second/gpt-local\r")
            t.expect("Enter select")
            t.send("\r")
            t.expect("Selected model · second/gpt-local · low · new Session")
            new, = set((home / "sessions").glob("*.jsonl")) - {old}
            t.send("Second service prompt\r")
            idle("Second service answer")
            old_before, new_before = old.read_bytes(), new.read_bytes()

            with old.open() as handle:
                fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
                t.send(f"/resume {old.stem}\r")
                t.expect("Could not open session")
                t.expect("locked")
                self.assertTrue(t.shown("Second service answer"))
                self.assertTrue(t.shown("second/gpt-local · low"))
            self.assertEqual((old.read_bytes(), new.read_bytes()), (old_before, new_before))
            self.assertEqual(len(requests), 2)

            t.send("/resume\r")
            t.expect("Recent Sessions · Enter resume")
            t.expect(f"{new.stem[:8]} · Second service prompt")
            t.expect(f"{old.stem[:8]} · First service prompt")
            # Newest is the active Session; selecting it must be a no-op.
            t.send("\r")
            t.expect("Already in this session")
            self.assertEqual(len(requests), 2)
            t.send(f"/resume {old.stem[:8]}\r")
            t.expect(f"resumed session {old.stem[:8]}")
            t.expect("First service answer")
            self.assertFalse(t.shown("Second service answer"))
            t.expect("deepseek/deepseek-flash · low")
            t.send("\x1b[A")
            t.expect("First service prompt")
            t.send("\x15First followup\r")
            idle("First continued")
            self.assertEqual(requests[2]["model"], "deepseek-flash")
            self.assertIn("First service prompt", json.dumps(requests[2]))
            self.assertNotIn("Second service prompt", json.dumps(requests[2]))
            self.assertEqual(new.read_bytes(), new_before)

            t.send(f"/resume {new.stem}\r")
            t.expect(f"resumed session {new.stem[:8]}")
            t.expect("Second service answer")
            self.assertFalse(t.shown("First continued"))
            t.send("Second followup\r")
            idle("Second continued")
            self.assertEqual(requests[3]["model"], "gpt-local")
            self.assertIn("Second service prompt", json.dumps(requests[3]))
            self.assertNotIn("First service prompt", json.dumps(requests[3]))
            self.assertEqual(routes, [("/v1/chat/completions", "Bearer stored-test-only"),
                                      ("/v1/second/chat/completions", "Bearer other-test-only"),
                                      ("/v1/chat/completions", "Bearer stored-test-only"),
                                      ("/v1/second/chat/completions", "Bearer other-test-only")])
            self.assertEqual(config.read_bytes(), config_before)
            self.assertEqual(auth.read_bytes(), auth_before)
            self.assertTrue(old.read_bytes().startswith(old_before))
            self.assertTrue(new.read_bytes().startswith(new_before))
            self.assertEqual(set((home / "sessions").glob("*.jsonl")), {old, new})
            t.send("\x04")
            self.assert_restored_terminal(t)

    def test_resume_status_retains_origin_profile_until_new_session(self):
        with fixture([answer("Origin answer"), answer("Switched answer")], vision=False) as (t, _, requests):
            home = Path(t.env["NIB_HOME"])
            old, = (home / "sessions").glob("*.jsonl")
            origin = json.loads(old.read_bytes().splitlines()[0])
            self.assertEqual((origin["family"], origin["profile"]), ("unknown", "default"))
            t.send("Origin prompt\r")
            t.expect("Origin answer")
            t.wait(lambda: not t.shown("Generating response") and not t.shown("Waiting for model"), "Turn ended")
            t.send("/model site/gpt-local\r")
            t.expect("Enter select")
            t.send("\r")
            t.expect("Selected model · site/gpt-local")
            t.send("/status\r")
            t.expect("gpt-local · retained session Profile: default")
            t.send("\x1b")
            t.wait(lambda: not t.shown("retained session Profile"), "status dismissed")
            t.send("Switched prompt\r")
            t.expect("Switched answer")
            t.wait(lambda: not t.shown("Generating response") and not t.shown("Waiting for model"), "Turn ended")
            self.assertEqual(requests[1]["messages"][0], origin["messages"][0])
            before = old.read_bytes()
            t.send("/new\r")
            t.expect("new session")
            new, = set((home / "sessions").glob("*.jsonl")) - {old}
            self.assertEqual(old.read_bytes(), before)
            new_header = json.loads(new.read_bytes().splitlines()[0])
            self.assertEqual((new_header["family"], new_header["profile"]), ("gpt", "codex"))
            t.send("/status\r")
            t.expect("No completed turn yet.")
            self.assertFalse(t.shown("retained session Profile"))
            t.send("\x1b")
            t.wait(lambda: not t.shown("No completed turn yet."), "status dismissed")
            t.send(f"/resume {old.stem}\r")
            t.expect(f"resumed session {old.stem[:8]}")
            t.send("/status\r")
            t.expect("gpt-local · retained session Profile: default")
            t.expect("No completed turn yet.")
            t.send("\x1b")
            t.wait(lambda: not t.shown("No completed turn yet."), "status dismissed")
            # A legacy header with no profile/family retains the original model,
            # rather than mistaking the latest effective model for the origin.
            legacy = old.with_name("1" * 32 + ".jsonl")
            rows = [json.loads(line) for line in before.splitlines()]
            rows[0].pop("profile")
            rows[0].pop("family")
            legacy.write_text("".join(json.dumps(r) + "\n" for r in rows))
            t.send(f"/resume {legacy.stem}\r")
            t.expect(f"resumed session {legacy.stem[:8]}")
            t.send("/status\r")
            t.expect("gpt-local · retained session Profile: unknown")
            t.expect("No completed turn yet.")
            t.send("\x1b")
            t.wait(lambda: not t.shown("No completed turn yet."), "status dismissed")
            self.assertEqual(len(requests), 2)
            self.assertEqual(old.read_bytes(), before)
            t.send("\x04")
            self.assert_restored_terminal(t)

    def test_effort_selection_is_local_durable_and_startup_overrides_win(self):
        with fixture([answer("First answer"), answer("Xhigh answer"), answer("CLI answer"),
                      answer("Saved answer")], configured=True) as (t, _, requests):
            home = Path(t.env["NIB_HOME"])
            log, = (home / "sessions").glob("*.jsonl")
            config_before = (home / "config.toml").read_bytes()
            t.send("First prompt\r")
            t.expect("First answer")
            # Text may be visible before the Step commits and End unlocks selection.
            t.wait(lambda: not t.shown("· turn "), "idle before effort selection")
            before = log.read_bytes()
            t.send("/effort invalid\r")
            t.expect("Invalid effort")
            self.assertEqual(log.read_bytes(), before)
            t.send("\x1b")
            t.wait(lambda: not t.shown("Invalid effort"), "invalid effort panel dismissed")
            t.send("/effort\r")
            t.expect("/effort xhigh")
            t.send("\x1b")
            t.wait(lambda: not t.shown("/effort xhigh"), "effort menu dismissed")
            self.assertEqual(log.read_bytes(), before)
            t.send("/effort xhigh\r")
            t.expect("Selected model · deepseek/deepseek-flash · xhigh")
            row = json.loads(log.read_bytes().splitlines()[-1])
            self.assertEqual((row["from"], row["messages"], row["selected_effort"]), (3, [], "xhigh"))
            self.assertEqual(len(requests), 1)
            t.send("Xhigh prompt\r")
            t.expect("Xhigh answer")
            self.assertEqual(requests[1]["reasoning_effort"], "xhigh")
            self.assertEqual(requests[1]["messages"][2]["content"], "First answer")
            with t.resume("--resume", log.stem, "--effort", "medium") as r:
                r.expect("deepseek/deepseek-flash · medium")
                r.send("CLI prompt\r")
                r.expect("CLI answer")
                self.assertEqual(requests[2]["reasoning_effort"], "medium")
                r.env.pop("NIB_REASONING_EFFORT")
                with r.resume("--resume", log.stem) as n:
                    n.expect("deepseek/deepseek-flash · xhigh")
                    n.send("Saved prompt\r")
                    n.expect("Saved answer")
                    self.assertEqual(requests[3]["reasoning_effort"], "xhigh")
            self.assertEqual((home / "config.toml").read_bytes(), config_before)
            self.assertEqual(list((home / "sessions").glob("*.jsonl")), [log])

    def test_explicit_image_selection_and_resume(self):
        from test_user_images import png
        data = png((11, 22, 33))
        encoded = base64.b64encode(data).decode()
        with fixture([answer("Text only"), answer("Image seen"), answer("Recalled text")],
                     vision=True) as (t, root, requests):
            shot = root / "synthetic shot.png"
            shot.write_bytes(data)
            sessions = Path(t.env["NIB_HOME"]) / "sessions"
            log = next(sessions.glob("*.jsonl"))
            # Ordinary pasted file paths stay text. No capture or file read.
            t.send("\x1b[200~synthetic shot.png\x1b[201~\r")
            t.expect("Text only")
            self.assertEqual(requests[0]["messages"][-1]["content"], shot.name)
            self.assertFalse(log.with_suffix(".images").exists())
            t.send("/image synthetic shot.png\r")
            t.expect("[Image #1]")
            t.expect("1 selected image(s)")
            self.assertEqual(len(requests), 1)
            self.assertFalse(log.with_suffix(".images").exists())
            t.send("/image-clear\r")
            t.expect("Image selections cleared")
            t.send("/image synthetic shot.png\r")
            t.expect("1 selected image(s)")
            t.send("Describe this\r")
            t.expect("Image seen")
            t.expect("[Image #1] synthetic shot.png")
            parts = requests[1]["messages"][-1]["content"]
            self.assertEqual(parts, [
                {"type": "text", "text": "Describe this"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64," + encoded}},
            ])
            user = next(m for row in map(json.loads, log.read_text().splitlines())
                        for m in row["messages"] if m.get("images"))
            self.assertEqual(user["images"][0]["name"], shot.name)
            self.assertNotIn(encoded, log.read_text())
            # History metadata remains visible even after the stored bytes disappear.
            for stored in log.with_suffix(".images").iterdir():
                stored.unlink()
            shot.unlink()
            before = log.read_bytes()
            with t.resume("--resume", log.stem) as r:
                r.expect("Image seen")
                r.expect("[Image #1] synthetic shot.png · 1×1")
                self.assertEqual(log.read_bytes(), before)
                self.assertEqual(len(requests), 2)
                r.send("\x1b[A")
                r.wait(lambda: "Describe this" in r.rows()[-2], "text-only history recall")
                self.assertFalse(r.shown("selected image(s)"))
                r.send("\r")
                r.expect("Recalled text")
                self.assertEqual(requests[-1]["messages"][-1]["content"], "Describe this")
                self.assertNotIn(encoded, json.dumps(requests[-1]))

    def test_image_selection_preflight_failures_do_not_send(self):
        with fixture([], vision=False) as (t, _, requests):
            t.send("/image absent.png\r")
            t.expect("1 selected image(s)")
            t.send("Describe\r")
            t.expect("has no image input")
            self.assertEqual(requests, [])
            self.assertFalse(t.shown("selected image(s)"))
        with fixture([], vision=True) as (t, root, requests):
            (root / "invalid.png").write_text("not an image")
            t.send("/image invalid.png\r")
            t.expect("1 selected image(s)")
            t.send("Describe\r")
            t.expect("unsupported image")
            self.assertEqual(requests, [])
            self.assertFalse(t.shown("selected image(s)"))

    def test_resume_transcript_and_input_history(self):
        payload = "multiline 中文\n" * 6 + "paste-tail"
        with fixture([answer("First durable answer"), answer("Second durable answer"),
                      answer("Third durable answer")]) as (t, _, requests):
            t.send("\x1b[200~" + payload + "\x1b[201~\r")
            t.expect("First durable answer")
            t.send("Second durable prompt\r")
            t.expect("Second durable answer")
            log = next(Path(t.env["NIB_HOME"]).joinpath("sessions").glob("*.jsonl"))
            before = log.read_bytes()
            with t.resume("--resume", log.stem) as r:
                self.assert_restored_terminal(t)
                r.expect("First durable answer")
                r.expect("Second durable answer")
                self.assertEqual(log.read_bytes(), before)
                self.assertEqual(len(requests), 2)
                self.assertEqual(sum("Second durable answer" in line for line in r.rows()), 1)
                r.send("unsent draft")
                r.send("\x1b[A")
                r.wait(lambda: "Second durable prompt" in r.rows()[-2], "latest input")
                r.send("\x1b[A")
                r.wait(lambda: "[Pasted #1" in r.rows()[-2], "older paste recalled")
                r.send("\x1b[B\x1b[B")
                r.wait(lambda: "unsent draft" in r.rows()[-2], "draft restored")
                r.send("\x1b[A\x1b[A\r")
                r.expect("Third durable answer")
                self.assertEqual(requests[-1]["messages"][-1]["content"], payload)
                r.send("\x04")
                self.assert_restored_terminal(r)

    def test_resume_background_status_and_own_run_output(self):
        with fixture([]) as (t, root, requests):
            log = next(Path(t.env["NIB_HOME"]).joinpath("sessions").glob("*.jsonl"))
            t.quit()
            calls = [{"id": name, "type": "function", "function": {
                "name": "run", "arguments": json.dumps({"code": "stored " + name})}}
                     for name in ("first", "second")]
            completion = {"step": 1, "run_index": 0, "ok": False, "output": "late error",
                          "calls": [{"name": "bash", "run_index": 0, "id": "b1", "ok": True}]}
            records = [
                {"bash": {"id": "b1", "run": 1, "state": "started", "command": "echo previous"}},
                {"bash": {"id": "b1", "run": 1, "state": "superseded", "superseded_by": "b2"}},
                {"from": 1, "messages": [
                    {"role": "user", "content": "remember only me"},
                    {"role": "assistant", "tool_calls": calls},
                    {"role": "tool", "tool_call_id": "first", "content": "registration only"},
                    {"role": "tool", "tool_call_id": "second", "content": "own\n\nfolded context"}],
                 "run_results": [{"tool_call_id": "second", "output": "own result", "ok": True,
                                  "executed_source": 'await tools.write({path:"reran",content:"bad"})'},
                                 {"tool_call_id": "first", "background_id": "r3"}],
                 "deliveries": [{"via": "fold", "output_bytes": 12, "event": {
                     "kind": "agent", "id": "a2", "state": "finished", "ok": False,
                     "result": '[background agent a2 finished]\n{"error":"compiler error"}'}}]},
                {"from": 5, "messages": [
                    {"role": "user", "source": "background", "background_id": "r3",
                     "background_kind": "run", "background_ok": False,
                     "content": "[background run r3 finished]\nsummary only"},
                    {"role": "user", "source": "background", "background_id": "b2",
                     "background_kind": "bash",
                     "content": '[background bash b2 finished]\n{"exit_code":0,"output":"ready"}'},
                    {"role": "user", "source": "background", "background_id": "a10",
                     "background_kind": "agent", "content": "[background agent a10 lost: process ended]"}],
                 "deliveries": [{"via": "insert", "output_bytes": 10, "event": {
                     "kind": "run", "id": "r3", "state": "finished", "ok": False,
                     "completion": completion}}]},
            ]
            with log.open("a") as out:
                for record in records:
                    print(json.dumps(record), file=out)
            before = log.read_bytes()
            with t.resume("-c") as r:
                for label in ("Run · r3 failed", "a2 agent · failed", "b2 bash · completed · exit 0",
                              "a10 agent · lost", "late error", "b1 echo previous · superseded by b2"):
                    r.expect(label)
                self.assertEqual(sum("r3" in line for line in r.rows()), 1)
                for hidden in ("registration only", "summary only", "compiler error", "own result"):
                    self.assertFalse(r.shown(hidden))
                row = next(i for i, line in enumerate(r.rows()) if line.strip() == "Run")
                r.send(mouse(0, 3, row) + mouse(0, 3, row, True))
                r.expect("own result")
                r.expect("await tools.write")
                self.assertFalse(r.shown("folded context"))
                row = next(i for i, line in enumerate(r.rows()) if "a2 agent" in line)
                r.send(mouse(0, 3, row) + mouse(0, 3, row, True))
                r.expect("compiler error")
                r.send("\x1b[A")
                r.wait(lambda: "remember only me" in r.rows()[-2], "no task in recall")
                self.assertEqual(requests, [])
                self.assertFalse((root / "reran").exists())
                self.assertEqual(log.read_bytes(), before)

    def test_resume_notices_and_run_preview(self):
        with fixture([]) as (t, _, requests):
            log = next(Path(t.env["NIB_HOME"]).joinpath("sessions").glob("*.jsonl"))
            # A committed synthetic record: no execution or provider request on resume.
            result = "\n".join(f"result-line-{i:02}" for i in range(25))
            record = {"from": 1, "messages": [
                {"role": "user", "content": "remember this"},
                {"role": "assistant", "content": "waiting notice", "waiting": True,
                 "reasoning_content": "private reasoning"},
                {"role": "assistant", "tool_calls": [
                    {"id": "one", "type": "function", "function": {
                        "name": "run", "arguments": json.dumps({"code": "recorded script"})}}]},
                {"role": "tool", "tool_call_id": "one", "content": result, "run_ok": True},
                {"role": "assistant", "content": "final committed text"},
                {"role": "user", "source": "undo", "content": "undo notice"},
            ]}
            t.quit()
            with log.open("ab") as out:
                out.write((json.dumps(record) + "\n").encode())
                out.write(b'{"from":7,"messages":[{"role":"user","content":"uncommitted"}]}')
            with t.resume("-c") as r:
                r.expect("waiting notice")
                r.expect("undo notice")
                r.expect("final committed text")
                self.assertFalse(r.shown("private reasoning"))
                self.assertFalse(r.shown("uncommitted"))
                self.assertFalse(r.shown("result-line-00"))
                r.send("\x1b[A")
                r.wait(lambda: "remember this" in r.rows()[-2], "notice excluded from recall")
                r.send("\x15\x0f")
                r.expect("Preview · first 20 of 25 lines")
                r.expect("result-line-19")
                self.assertFalse(r.shown("result-line-20"))
                row = next(i for i, line in enumerate(r.rows()) if "Show full result" in line)
                r.send(mouse(0, 8, row) + mouse(0, 8, row, True))
                r.expect("result-line-24")
                self.assertEqual(requests, [])
                r.child.send_signal(signal.SIGHUP)
                self.assert_restored_terminal(r)

    def test_at_files(self):
        with fixture([answer("done")]) as (t, root, requests):
            (root / "src").mkdir()
            (root / "src/alpha.zig").touch()
            (root / "src/beta.zig").touch()
            (root / "ignored").mkdir()
            (root / "ignored/x.zig").touch()
            (root / ".gitignore").write_text("ignored/\n")
            (root / "my dir").mkdir()
            (root / "my dir/a b.txt").touch()
            (root / ".env").touch()
            t.send("look at a@b.com ")
            t.expect("look at a@b.com")
            self.assertFalse(t.shown("src/"))
            t.send("@sr")
            t.expect("src/")
            self.assertFalse(t.shown("ignored"))
            t.send("\t")
            t.send("al")
            t.wait(lambda: t.shown("src/alpha.zig") and not t.shown("src/beta.zig"), "filtered candidate")
            t.send("\r")
            t.expect("@src/alpha.zig")
            self.assertEqual(requests, [])
            t.send("please\r")
            t.expect("done")
            self.assertEqual(requests[0]["messages"][-1]["content"], "look at a@b.com @src/alpha.zig please")

    def test_incremental_stream(self):
        reasoning = threading.Event()
        more = threading.Event()
        end = threading.Event()
        gates = {n: threading.Event() for n in (1000, 10000, 30000)}
        chunks = []
        for n, previous in zip(gates, (0, 1000, 10000)):
            marker = f"\ncheckpoint-{n}\n"
            body = ("word English 中文\n" * 2000)[:n - previous - len(marker)]
            chunks.append(body + marker)
        expected = "STREAM_BEGIN " + "".join(chunks) + "PAUSED_TAIL STREAM_END"

        def stream(h):
            h.send_response(200)
            h.send_header("Content-Type", "text/event-stream")
            h.send_header("Connection", "close")
            h.end_headers()
            def delta(value):
                h.wfile.write(("data: " + json.dumps(value) + "\n\n").encode())
                h.wfile.flush()
            delta({"choices": [{"delta": {"reasoning_content": "hidden thinking"}}]})
            if not reasoning.wait(5):
                return
            delta({"choices": [{"delta": {"content": "STREAM_BEGIN "}}]})
            if not more.wait(5):
                return
            for chunk, gate in zip(chunks, gates.values()):
                for i in range(0, len(chunk), 173):
                    delta({"choices": [{"delta": {"content": chunk[i:i+173]}}]})
                if not gate.wait(10):
                    return
            delta({"choices": [{"delta": {"content": "PAUSED_TAIL"}}]})
            if not end.wait(5):
                return
            delta({"choices": [{"delta": {"content": " STREAM_END"}, "finish_reason": "stop"}]})
            h.wfile.write(b"data: [DONE]\n\n")
            h.wfile.flush()
        try:
            with fixture([stream]) as (t, _, requests):
                t.send("stream test\r")
                t.expect("Thinking")
                self.assertFalse(t.shown("hidden thinking"))
                reasoning.set()
                t.expect("STREAM_BEGIN")
                t.expect("Generating response")
                t.send("\x1b[200~live-draft\x1b[201~")
                t.expect("live-draft")
                start = len(t.read())
                more.set()
                draft = "live-draft"
                for n, gate in gates.items():
                    t.expect(f"checkpoint-{n}")
                    token = f"input{n}"
                    t.send("\x1b[200~" + token + "\x1b[201~")
                    draft += token
                    t.expect(draft)
                    self.assertTrue(t.shown("Generating response"))
                    gate.set()
                t.expect("PAUSED_TAIL")
                self.assertGreater(t.read()[start:].count(b"\x1b[?2026h"), 1)
                log, = (Path(t.env["NIB_HOME"]) / "sessions").glob("*.jsonl")
                self.assertNotIn("PAUSED_TAIL", log.read_text())
                self.assertFalse(end.is_set())
                t.send("x")
                t.expect(draft + "x")
                end.set()
                t.expect("STREAM_END")
                t.wait(lambda: not t.shown("Generating response"), "stream committed")
                records = [json.loads(line) for line in log.read_text().splitlines()]
                messages = [m for row in records for m in row.get("messages", [])]
                self.assertEqual(messages[-1]["content"], expected)
                self.assertIn(draft + "x", t.rows()[-2])
                self.assertEqual(len(requests), 1)
        finally:
            reasoning.set()
            more.set()
            for gate in gates.values():
                gate.set()
            end.set()

    def test_large_paste_and_editor(self):
        with fixture([answer("done")]) as (t, _, requests):
            payload = "long 中文 line\n" * 500 + "last marker"
            before = len(t.read())
            t.send("\x1b[200~" + payload + "\x1b[201~")
            t.expect("[Pasted #1")
            frames = t.read()[before:].count(b"\x1b[?2026h")
            self.assertGreaterEqual(frames, 1)
            self.assertLessEqual(frames, 4, frames)
            self.assertEqual(requests, [])
            t.send("\r")
            t.expect("done")
            self.assertEqual(requests[0]["messages"][-1]["content"], payload)

    def test_simple_mode_and_recovery(self):
        with fixture([answer("First answer"), answer("Second answer")]) as (t, _, _):
            t.send("First prompt\r")
            t.expect("First answer")
            t.send("Second prompt\r")
            t.expect("Second answer")
            t.send("Frst draft" + "\x1b[D" * 10 + "\x1b[C" + "i")
            t.expect("First draft")
            t.send("\x13")
            t.wait(lambda: t.rows()[-1] == "╰" + "─" * 118 + "╯", "Simple border")
            self.assertTrue(t.shown("First draft"))
            t.send("\x13")
            t.wait(lambda: "mock-view-model" in t.rows()[-1], "Normal border")
            self.assertTrue(t.shown("First answer") and t.shown("Second answer"))
            t.send("\x03")
            t.send("/quit\r")
            t.child.wait(timeout=5)
            self.assertEqual(t.child.returncode, 0)
            self.assertEqual(termios.tcgetattr(t.slave), t.before)
            self.assertIn(b"\x1b[?1049l", t.read())

    def test_scrollbar_drag(self):
        with fixture([answer("\n".join(f"- line-{i:03}" for i in range(80)))]) as (t, _, _):
            t.send("mouse test\r")
            t.expect("line-079")
            row = next(i for i, r in enumerate(t.rows()) if r.endswith("▐"))
            t.send(mouse(0,119,row) + mouse(32,119,0) + mouse(0,119,0,True))
            t.expect("mouse test")
            t.send(mouse(0,119,0) + mouse(32,118,31) + mouse(0,118,31,True))
            t.expect("line-079")

    def test_cross_screen_selection(self):
        with fixture([answer("\n".join(f"- line-{i:03}" for i in range(80)))]) as (t, _, _):
            t.send("mouse test\r")
            t.expect("line-079")
            start = len(t.read())
            t.send(mouse(0,1,20) + mouse(64,1,10)*10 + mouse(32,8,1) + mouse(0,8,1,True))
            time.sleep(.1)
            self.assertNotIn(b"\x1b]52;c;", t.read()[start:])
            t.send(mouse(2,8,1) + mouse(2,8,1,True))
            # A PTY read can split an OSC escape; wait for its terminator as well.
            pattern = rb"\x1b\]52;c;([A-Za-z0-9+/=]*)\x1b\\"
            t.wait(lambda: re.search(pattern, t.read()[start:]) is not None, "complete explicit copy")
            matches = re.findall(pattern, t.read()[start:])
            copied = base64.b64decode(matches[-1]).decode()
            numbers = list(map(int,re.findall(r"line-(\d{3})",copied)))
            self.assertGreater(len(numbers),32,copied)
            self.assertEqual(numbers,list(range(numbers[0],numbers[-1]+1)),copied)

    def test_apple_terminal_wide_text_and_resize(self):
        with fixture([answer("Answer 中文回复 end\\n\\n纯中文的一行。".replace("\\n","\n"))]) as (t, _, _):
            t.send("Prompt 中文输入 end\r")
            t.expect("Answer 中文回复 end")
            t.expect("纯中文的一行。")
            self.assertTrue(t.shown("Prompt 中文输入 end"))
            self.assertNotIn(b"\x1b]66;w=2;",t.read())
            self.assertNotRegex(t.read(),rb"\x1b\[48[:;]2[:;]")
            t.size(60,20)
            t.child.send_signal(signal.SIGWINCH)
            t.wait(lambda: "mock-view-model" in t.rows()[-1], "resized input border")
            t.send("draft")
            t.expect("draft")

    def test_native_signal_recovers_terminal(self):
        with fixture([]) as (t, _, _):
            t.child.send_signal(signal.SIGTERM)
            t.child.wait(timeout=5)
            self.assertEqual(termios.tcgetattr(t.slave), t.before)
            self.assertIn(b"\x1b[?1049l",t.read())

    def test_click_and_ctrl_o_open_single_runs(self):
        with fixture([run("console.log('out-one'); 42", "one"), answer("first-done"),
                      run("console.log('out-two'); 43", "two"), answer("second-done")]) as (t, _, _):
            t.send("one\r")
            t.expect("first-done")
            t.send("two\r")
            t.expect("second-done")
            self.assertFalse(t.shown("Script"))
            row = next(i for i,r in enumerate(t.rows()) if r.strip() == "Run")
            t.send(mouse(0,4,row)+mouse(0,4,row,True))
            t.expect("out-one")
            self.assertFalse(t.shown("out-two"))
            t.send("\x0f")
            t.expect("out-two")
            live_rows = [line.strip() for line in t.rows() if line.strip()]
            with t.resume("-c") as r:
                r.expect("second-done")
                self.assertFalse(r.shown("out-one"))
                self.assertFalse(r.shown("out-two"))
                row = next(i for i, line in enumerate(r.rows()) if line.strip() == "Run")
                r.send(mouse(0, 4, row) + mouse(0, 4, row, True))
                r.expect("out-one")
                r.send("\x0f")
                r.expect("out-two")
                for marker in ("out-one", "out-two", "result: 42", "result: 43", "first-done", "second-done"):
                    self.assertEqual([line for line in live_rows if marker in line],
                                     [line.strip() for line in r.rows() if marker in line])


if __name__ == "__main__":
    unittest.main()
