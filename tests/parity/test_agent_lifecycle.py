"""Offline CLI lifecycle probes. Run directly; optionally set NIB_ZIG_REFERENCE_BIN
to a build of 87d4578afce2723267de4599b8df178185e200c8 for the shared cases.
No child is instructed to use host tools, even on the full Zig implementation.
"""
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import threading
import time
import unittest

import test_provider_streaming as streaming

if os.name == "posix":
    import fcntl


def records(path):
    return list(map(json.loads, path.read_bytes().splitlines()))


def users(messages):
    return [m["content"] for m in messages if m.get("role") == "user"]


class Lifecycle:
    binary = streaming.BIN

    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="nib-lifecycle-")
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name).resolve()
        self.cwd = root / "project"
        self.cwd.mkdir()
        self.sessions = root / "home" / "sessions"
        self.mock = streaming.Mock()
        self.addCleanup(self.mock.close)
        self.held = threading.Event()
        self.disconnected = threading.Event()
        self.sibling = threading.Barrier(2, timeout=5)
        self.mock.serve = self.respond
        self.env = dict(HOME=str(root), USERPROFILE=str(root), NIB_HOME=str(root / "home"),
                        CODEX_HOME=str(root / "codex"), PATH=os.defpath,
                        NIB_PROVIDER="chat_completions", NIB_MODEL="mock",
                        NIB_CONTEXT_WINDOW="128000", NIB_API_KEY="synthetic",
                        NIB_BASE_URL=f"http://127.0.0.1:{self.mock.server_port}/v1",
                        NO_PROXY="127.0.0.1")

    def respond(self, h, body, attempt):
        prompt = users(body["messages"])[-1]
        if not prompt.startswith("child:"):
            code = next(self.codes, None)
            h.begin()
            if code:
                h.chunk(streaming.delta(tool_calls=[dict(index=0, id=f"run-{attempt}",
                    type="function", function=dict(name="run", arguments=json.dumps({"code": code})))]))
                h.finish_stream("tool_calls", streaming.usage(0, 0, 0))
            else:
                h.chunk(streaming.delta(content="parent done"))
                h.finish_stream(tokens=streaming.usage(0, 0, 0))
            return
        if prompt in ("child:bad", "child:good"):
            self.sibling.wait()
        if prompt == "child:gate":
            self.assertTrue(self.held.wait(5))
        if prompt == "child:bad":
            h.send_error(400, "synthetic rejection")
            return
        if prompt == "child:hold":
            # No response headers and no natural completion within the CLI bound.
            self.held.set()
            h.close_connection = True
            h.connection.settimeout(30)
            try:
                self.assertEqual(h.connection.recv(1), b"")
            except ConnectionResetError:
                pass
            self.disconnected.set()
            return
        h.begin()
        h.chunk(streaming.delta(content="answer:" + prompt))
        reason = "length" if prompt == "child:short" else "stop"
        h.finish_stream(reason, streaming.usage(11, 3, 2))

    def ask(self, *codes, resume=None, interrupt=False):
        self.codes = iter(codes)
        cmd = [self.binary, "ask", "--json"]
        if resume:
            cmd.extend(["--resume", resume])
        with subprocess.Popen([*cmd, "parent"], cwd=self.cwd, env=self.env,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as p:
            try:
                if interrupt:
                    self.assertTrue(self.held.wait(6), self.mock.errors)
                    p.send_signal(signal.SIGINT)
                out, err = p.communicate(timeout=4 if interrupt else 10)
            finally:
                if p.poll() is None:
                    p.kill()
                    p.communicate()
        if self.held.is_set():
            self.assertTrue(self.disconnected.wait(1), "child transport still open")
        self.assertFalse(self.mock.errors, self.mock.errors)
        self.assertEqual(p.returncode != 0, interrupt, out + err)
        events = list(map(json.loads, out.splitlines()))
        sid = events[0]["start"]["session_id"]
        if resume:
            self.assertEqual(sid, resume)
        if interrupt:
            return sid
        runs = [e["run_end"] for e in events if "run_end" in e]
        self.assertEqual(len(runs), len(codes), out)
        self.assertTrue(all(r["ok"] for r in runs), runs)
        results = [json.loads(r["output"].removeprefix("result: ")) for r in runs]
        return sid, results, events[-1]["end"]["usage"]

    def child(self, parent, task="a1"):
        rows = records(self.sessions / (parent + ".jsonl"))
        ids = [row["agent_session"]["session"] for row in rows
               if row.get("agent_session", {}).get("id") == task]
        self.assertEqual(len(ids), 1, ids)
        path = self.sessions / (ids[0] + ".jsonl")
        self.assertEqual(records(path)[0]["parent_session_id"], parent)
        return path

    def history(self, path, prompts):
        logged = [m for row in records(path) for m in row.get("messages", [])]
        self.assertEqual(users(logged), prompts)
        bodies = [r["body"] for r in self.mock.observed()
                  if users(r["body"]["messages"])[-1] == prompts[-1]]
        self.assertEqual(len(bodies), 1)
        self.assertEqual(users(bodies[0]["messages"]), prompts)
        if self.binary == streaming.BIN:
            for request in self.mock.observed():
                body = request["body"]
                if users(body["messages"])[-1].startswith("child:"):
                    self.assertFalse(body.get("tools"))
        return logged

    def test_timeout_releases_log_and_reuses_in_same_run(self):
        code = """
        const seed = await tools.agent({prompt:"child:seed"});
        const failed = await tools.agent({resume:seed.id,prompt:"child:hold",timeout_ms:1200});
        const next = await tools.agent({resume:failed.id,prompt:"child:next"});
        [seed,failed,next]
        """
        start = time.monotonic()
        parent, [(seed, failed, after)], usage = self.ask(code)
        self.assertLess(time.monotonic() - start, 6)
        self.assertTrue(self.held.is_set())
        self.assertEqual([r["id"] for r in (seed, failed, after)], ["a1"] * 3)
        self.assertTrue(seed["ok"] and after["ok"])
        self.assertFalse(failed["ok"])
        self.assertIn("timeout", failed["error"].lower())
        self.assertEqual(failed["usage"]["prompt_tokens"], 0)
        self.assertEqual(usage["prompt_tokens"], 22)
        self.history(self.child(parent), ["child:seed", "child:hold", "child:next"])

    def test_cancel_new_foreground_before_headers_and_restart(self):
        self.cancel_and_restart(background=False, seed=False)

    def test_cancel_new_background_before_headers_and_restart(self):
        self.cancel_and_restart(background=True, seed=False)

    def test_cancel_foreground_continuation_before_headers_and_restart(self):
        self.cancel_and_restart(background=False, seed=True)

    def test_cancel_background_continuation_before_headers_and_restart(self):
        self.cancel_and_restart(background=True, seed=True)

    def cancel_and_restart(self, *, background, seed):
        prompts = []
        parent = None
        if seed:
            parent, _, _ = self.ask('await tools.agent({prompt:"child:seed"})')
            prompts.append("child:seed")
        args = dict(prompt="child:hold", background=background)
        if seed:
            args["resume"] = "a1"
        parent = self.ask(f"await tools.agent({json.dumps(args)})", resume=parent, interrupt=True)
        path = self.child(parent)
        prompts.append("child:hold")
        self.assertEqual(users([m for r in records(path) for m in r.get("messages", [])]), prompts)
        with path.open("r+") as f:
            fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
        _, [result], usage = self.ask('await tools.agent({resume:"a1",prompt:"child:next"})',
                                      resume=parent)
        self.assertTrue(result["ok"], result)
        self.assertEqual(usage["prompt_tokens"], 11)
        self.assertEqual(self.child(parent), path)
        logged = self.history(path, prompts + ["child:next"])
        self.assertEqual([m["content"] for m in logged if m.get("role") == "assistant"],
                         ["answer:" + p for p in prompts[:-1]] +
                         ["[interrupted: process terminated]", "answer:child:next"])

    def test_sibling_failure_is_data_and_does_not_lose_usage(self):
        code = """
        const [bad,good] = await Promise.all(["bad","good"].map(name =>
            tools.agent({prompt:"child:"+name})));
        const retry = await tools.agent({resume:bad.id,prompt:"child:retry"});
        [bad,good,retry]
        """
        parent, [(bad, good, retry)], usage = self.ask(code)
        self.assertFalse(bad["ok"])
        self.assertTrue(bad["error"])
        self.assertNotEqual(bad["id"], good["id"])
        self.assertEqual(bad["id"], retry["id"])
        self.assertEqual(bad["usage"]["prompt_tokens"], 0)
        for result, name in [(good, "good"), (retry, "retry")]:
            self.assertTrue(result["ok"], result)
            self.assertEqual(result["text"], "answer:child:" + name)
            self.assertEqual(result["usage"]["prompt_tokens"], 11)
        self.assertEqual((usage["prompt_tokens"], usage["completion_tokens"]), (22, 6))
        self.history(self.child(parent, bad["id"]), ["child:retry"])
        self.history(self.child(parent, good["id"]), ["child:good"])

    def test_locked_or_foreign_child_is_not_started(self):
        parent, _, _ = self.ask('await tools.agent({prompt:"child:seed"})')
        path = self.child(parent)
        before = path.read_bytes()
        code = """await Promise.all([false,true].map(background =>
            tools.agent({resume:"a1",background,prompt:"child:forbidden"})))"""
        with path.open("r+") as f:
            fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
            _, [locked], _ = self.ask(code, resume=parent)
            if self.binary == streaming.BIN:
                # Even a background-only request must fail before registration.
                _, [again], _ = self.ask(
                    'await tools.agent({resume:"a1",background:true,prompt:"child:forbidden"})',
                    resume=parent)
                self.assertFalse(again["ok"])
        _, [foreign], _ = self.ask(code)
        for r in locked + foreign:
            self.assertFalse(r["ok"], r)
            self.assertTrue(r["error"])
        self.assertEqual(path.read_bytes(), before)
        self.assertFalse(any("child:forbidden" == users(r["body"]["messages"])[-1]
                             for r in self.mock.observed()))
        _, [result], _ = self.ask('await tools.agent({resume:"a1",prompt:"child:next"})',
                                  resume=parent)
        self.assertTrue(result["ok"])
        self.history(path, ["child:seed", "child:next"])


@unittest.skipUnless(os.name == "posix", "POSIX signals and advisory locks")
class RustLifecycle(Lifecycle, unittest.TestCase):
    def test_stop_join_wait_and_resume_while_original_server_still_held(self):
        # Gate stop on a second child response, not a timing assumption.
        code = """
        const job = await tools.agent({prompt:"child:hold",background:true});
        const gate = await tools.agent({prompt:"child:gate"});
        const busy = await tools.agent({resume:job.id,prompt:"child:forbidden"});
        const stop = await tools.stop({id:job.id,reason:"fixture cancellation"});
        const waited = await tools.wait([job.id]);
        const next = await tools.agent({resume:job.id,prompt:"child:next"});
        [gate.ok,busy.ok,stop.stopped,waited.results[0].ok,next.ok,next.id]
        """
        start = time.monotonic()
        parent, [result], usage = self.ask(code)
        self.assertLess(time.monotonic() - start, 5)
        self.assertEqual(result, [True, False, True, False, True, "a1"])
        self.assertEqual(usage, streaming.usage(22, 6, 4))
        self.history(self.child(parent), ["child:hold", "child:next"])
        self.assertEqual(len(self.mock.observed()), 5)

    def test_same_id_with_foreign_parent_mapping_fails_before_repair(self):
        owner, _, _ = self.ask('await tools.agent({prompt:"child:seed"})')
        other, _, _ = self.ask('await tools.agent({prompt:"child:other"})')
        foreign = self.child(owner)
        local = self.child(other)
        # Simulate a stale/misbound journal. Opening the wrong child for
        # recovery would alter its torn tail even without a model request.
        with foreign.open("ab") as f:
            f.write(b'{"torn":')
        before = foreign.read_bytes()
        journal = self.sessions / (other + ".jsonl")
        rows = records(journal)
        binding = next(r["agent_session"] for r in rows if "agent_session" in r)
        self.assertEqual(binding["session"], local.stem)
        binding["session"] = foreign.stem
        journal.write_text("".join(json.dumps(row) + "\n" for row in rows))
        count = len(self.mock.observed())
        _, [failed], usage = self.ask(
            'await tools.agent({resume:"a1",prompt:"child:forbidden"})', resume=other)
        self.assertFalse(failed["ok"])
        self.assertEqual(usage, streaming.usage(0, 0, 0))
        self.assertEqual(len(self.mock.observed()), count + 2)
        self.assertEqual(foreign.read_bytes(), before)
        self.assertFalse(any("background" in r for r in records(journal)[len(rows):]))

    def test_rejected_completed_reply_retains_usage_but_not_history(self):
        code = """
        const failed = await tools.agent({prompt:"child:short"});
        const retry = await tools.agent({resume:failed.id,prompt:"child:retry"});
        [failed,retry]
        """
        parent, [(failed, retry)], usage = self.ask(code)
        self.assertFalse(failed["ok"])
        self.assertEqual(failed["text"], "")
        self.assertTrue(retry["ok"])
        self.assertEqual(failed["usage"], streaming.usage(11, 3, 2))
        self.assertEqual(usage, streaming.usage(22, 6, 4))
        self.history(self.child(parent), ["child:retry"])


if os.environ.get("NIB_ZIG_REFERENCE_BIN") and os.name == "posix":
    class ZigLifecycle(Lifecycle, unittest.TestCase):
        binary = Path(os.environ["NIB_ZIG_REFERENCE_BIN"]).resolve()


if __name__ == "__main__":
    unittest.main()
