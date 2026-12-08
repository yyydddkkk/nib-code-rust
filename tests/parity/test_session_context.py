"""Session prompt and context tests using the current Chat Completions mock."""
import hashlib
import json
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import test_loop
from test_loop import answer, run_call


class SessionContextTest(unittest.TestCase):
    setUp = test_loop.LoopTest.setUp
    tearDown = test_loop.LoopTest.tearDown
    invoke = test_loop.LoopTest.invoke

    def ask(self, *args, ok=True):
        result = self.invoke("ask", "--json", *args)
        self.assertEqual(result.returncode == 0, ok, result.stdout+result.stderr)
        self.assertEqual(result.stderr, "")
        events = [json.loads(line) for line in result.stdout.splitlines()]
        self.assertIn("end" if ok else "error", events[-1])
        return events

    def log(self, events):
        path = Path(self.env["NIB_HOME"]) / "sessions" / (events[0]["start"]["session_id"]+".jsonl")
        return [json.loads(line) for line in path.read_text().splitlines()]

    def test_instructions_profiles_and_frozen_resume(self):
        home = Path(self.env["NIB_HOME"])
        home.mkdir()
        (home / "AGENTS.md").write_text("GLOBAL_MARKER")
        (self.cwd / ".git").write_text("gitdir: /unused")
        (self.cwd / "AGENTS.md").write_text("PROJECT_MARKER")
        self.cwd = self.cwd / "sub"
        self.cwd.mkdir()
        (self.cwd / "AGENTS.md").write_text("NOT_ROOT")
        self.env.update(NIB_MODEL="proxy/DeepSeek-flash", NIB_TUNE="validation=existing-only")
        self.replies.append(answer("first"))
        events = self.ask("one")
        header = self.log(events)[0]
        system = header["messages"][0]["content"]
        self.assertLess(system.index("GLOBAL_MARKER"), system.index("PROJECT_MARKER"))
        self.assertNotIn("NOT_ROOT", system)
        base = system.split("\n\nInstructions below apply in order; later instructions take priority.\n")[0]
        self.assertEqual(header["system_sha"], hashlib.sha256(base.encode()).hexdigest()[:12])
        self.assertEqual((header["family"], header["profile"]), ("deepseek", "deepseek"))
        self.assertEqual(header["tuning"], dict(delivery="tool", validation="existing-only", continuation="generic"))
        (home / "AGENTS.md").write_text("CHANGED")
        self.env["NIB_TUNE"] = "invalid"
        self.replies.append(answer("second"))
        resumed = self.ask("-c", "two")
        self.assertEqual(self.log(resumed)[0], header)
        self.assertEqual(self.requests[-1][2]["messages"][0]["content"], system)
        self.ask("invalid tuning", ok=False)
        self.assertEqual(len(self.requests), 2)

    def test_model_families(self):
        for model, family, profile in [
            ("openai/GPT-6", "gpt", "codex"),
            ("codex", "gpt", "codex"),
            ("anthropic/claude-sonnet", "claude", "claude"),
            ("google/gemini-3", "gemini", "default"),
            ("proxy/unknown", "unknown", "default"),
        ]:
            self.env["NIB_MODEL"] = model
            self.replies.append(answer("done"))
            header = self.log(self.ask("profile"))[0]
            self.assertEqual((header["family"], header["profile"]), (family, profile))
            self.assertEqual(header["tuning"], dict(delivery="user", validation="single", continuation="generic"))

    def test_explicit_step_cap_countdown(self):
        self.env["NIB_MAX_STEPS"] = "2"
        self.replies.extend([run_call("1"), run_call("2")])
        # Distinct call IDs within the same Turn.
        self.replies[1]["choices"][0]["message"]["tool_calls"][0]["id"] = "run-2"
        events = self.ask("loop", ok=False)
        self.assertEqual(events[-1]["error"]["steps"], 2)
        self.assertIn("stopped after 2 steps", events[-1]["error"]["message"])
        self.assertEqual(len(self.requests), 2)
        header, *steps = self.log(events)
        self.assertIn("at most 2 Steps", header["messages"][0]["content"])
        for step, left in zip(steps, (1, 0)):
            self.assertEqual(step["run_results"][0]["remaining_steps"], left)
            self.assertTrue(step["messages"][-1]["content"].endswith(f"[{left} Steps left in this Turn]"))
        self.assertEqual(self.requests[1][2]["messages"][-1], steps[0]["messages"][-1])

    def test_compaction_preserves_pending_user_and_replays_replacement(self):
        self.env["NIB_CONTEXT_WINDOW"] = "2000"
        for i in range(3):
            self.replies.append(answer("x"*1400))
            self.ask("prior", *(["-c"] if i else []))
        self.replies.extend([answer("summary"), answer("final")])
        events = self.ask("-c", "pending " + "z"*500)
        self.assertTrue(any("compacted context:" in e.get("notice","") for e in events))
        summarize, continued = [r[2] for r in self.requests[-2:]]
        self.assertNotIn("tools", summarize)
        self.assertEqual(summarize["thinking"], {"type":"disabled"})
        self.assertIn("max_tokens", summarize)
        self.assertEqual(continued["messages"][-1]["content"], "pending " + "z"*500)
        replacement = next(r for r in self.log(events) if r["messages"] and
                           r["messages"][0].get("content","").startswith("Earlier session summary:"))
        self.assertLessEqual(replacement["context_tokens"], 1000)
        self.assertNotIn("usage", replacement)
        self.assertEqual(events[-1]["end"]["steps"], 1)
        self.replies.append(answer("again"))
        self.ask("-c", "next")
        self.assertEqual(self.requests[-1][2]["messages"],
                         continued["messages"] + [{"role":"assistant","content":"final"},{"role":"user","content":"next"}])


if __name__ == "__main__":
    unittest.main()
