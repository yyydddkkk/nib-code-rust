"""Offline background record fixtures, not end-to-end agent execution parity.

Build cargo build --locked --example background_fixture in this worktree.
The fixture executable links the same nib library as the worktree binary;
it deliberately does not register a production CLI command or host tools.
"""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
BIN = Path(os.environ.get("NIB_BACKGROUND_TEST_BIN",
                          ROOT / "target/debug/examples/background_fixture")).resolve()


def records(*items):
    return "".join(json.dumps(item, ensure_ascii=False) + "\n" for item in items)


def start(id, kind):
    return {"background": {"id": id, "kind": kind, "state": "started"}}


class BackgroundTest(unittest.TestCase):
    def invoke(self, mode, text="", ok=True):
        with tempfile.TemporaryDirectory(prefix="nib-bg-") as temporary:
            root = Path(temporary)
            env = {key: value for key, value in os.environ.items()
                   if not key.startswith(("NIB_", "OPENAI_", "CODEX_", "ANTHROPIC_", "DEEPSEEK_"))}
            env.update(HOME=str(root), USERPROFILE=str(root),
                       NIB_HOME=str(root / "nib"), CODEX_HOME=str(root / "codex"))
            result = subprocess.run([str(BIN), mode], input=text, text=True,
                                    capture_output=True, env=env, cwd=root, timeout=10)
            self.assertEqual(result.returncode == 0, ok, result.stdout + result.stderr)
            self.assertFalse((root / "nib").exists())
            self.assertFalse((root / "codex").exists())
            return json.loads(result.stdout) if ok else result.stderr

    def test_detached_survives_normal_turn_and_stop_is_idempotent(self):
        result = self.invoke("lifecycle")
        self.assertEqual([event["id"] for event in result["starts"]], ["a1", "b1", "r1"])
        self.assertTrue(all(event["state"] == "started" for event in result["starts"]))
        self.assertEqual(result["blocked"], ["a1"])
        self.assertTrue(result["survives"])
        self.assertTrue(result["blank_rejected"])
        self.assertTrue(result["unknown_rejected"])
        self.assertEqual(result["stop"], {"id": "b1", "stopped": True,
                                         "reason": "mock requested cancellation"})
        self.assertEqual(result["notice"], "Task canceled; unfinished validation has no passing result. Restarting repeats its work.")
        self.assertFalse(result["repeat"]["stopped"])
        self.assertIsNone(result["repeat_notice"])

    def test_failed_receiver_carries_bytes_and_fold_charges_next_step(self):
        result = self.invoke("lifecycle")
        insert = result["insert"]
        self.assertNotIn("output_bytes", insert)
        self.assertEqual([m["background_id"] for m in insert["messages"]], ["a1", "b1"])
        self.assertEqual([m["background_ok"] for m in insert["messages"]], [True, False])
        self.assertTrue(result["failed"])
        for message, delivery in zip(insert["messages"], insert["deliveries"], strict=True):
            self.assertEqual(message["source"], "background")
            self.assertEqual(message["role"], "user")
            self.assertEqual(delivery["via"], "insert")
            self.assertEqual(delivery["output_bytes"], len(message["content"].encode("utf-8")))
            self.assertEqual(delivery["event"]["id"], message["background_id"])
        folded = result["fold"]
        self.assertEqual(folded["output_bytes"], 5 + sum(d["output_bytes"] for d in insert["deliveries"]))
        self.assertEqual(folded["fold_text"], "\n\n[background run r1 finished]\nfold")
        self.assertEqual(folded["messages"], [])
        self.assertEqual(folded["deliveries"][0]["via"], "fold")
        fold_bytes = len(folded["fold_text"][2:].encode("utf-8"))
        self.assertEqual(folded["deliveries"][0]["output_bytes"], fold_bytes)
        self.assertEqual(result["later"]["output_bytes"], 7 + fold_bytes)
        self.assertEqual(result["last"]["output_bytes"], 9)
        self.assertEqual(result["later"]["deliveries"], [])
        self.assertEqual(result["last"]["deliveries"], [])

    def test_resume_legacy_same_id_pairs_and_missing_terminal_repair(self):
        header = records({"from": 0, "messages": [{"role": "system", "content": "s"}]},
                         start("a1", "agent"), start("b7", "bash"), start("a1", "agent"),
                         {"agent_session": {"id": "a1", "session": "child", "fork": True}},
                         {"from": 1, "messages": [{"role": "user", "content": "你好🙂",
                          "source": "background", "background_id": "a1", "background_ok": True}]},
                         {"from": 2, "messages": [], "calls": [{"id": "r8"}],
                          "task_ids": {"agent": 201, "bash": 8, "run": 7}})
        result = self.invoke("recover", header)
        self.assertEqual(result["ids"], {"agent": 201, "bash": 8, "run": 8})
        self.assertEqual(result["agent_sessions"], [{"id": "a1", "session": "child", "fork": True}])
        self.assertEqual(result["pending_bytes"], 10)
        self.assertEqual(result["repairs"], [{"background": {"id": "a1", "kind": "agent",
                                                              "state": "finished", "ok": True}}])
        lost = result["lost"]
        self.assertEqual([m["content"] for m in lost["messages"]],
                         ["[background bash b7 lost: process ended]",
                          "[background agent a1 lost: process ended]"])
        self.assertTrue(all("background_ok" not in m for m in lost["messages"]))
        self.assertEqual([d["event"]["state"] for d in lost["deliveries"]], ["lost", "lost"])
        once = header + records(*result["repairs"],
                                {"from": 2, "messages": lost["messages"], "deliveries": lost["deliveries"]})
        restored = self.invoke("recover", once)
        self.assertEqual(restored["lost"]["messages"], [])
        self.assertEqual(restored["repairs"], [])
        self.assertEqual(restored["pending_bytes"], 10 + sum(d["output_bytes"] for d in lost["deliveries"]))
        charged = self.invoke("recover", once + records({"from": 4, "model_ms": 0, "messages": [], "deliveries": []}))
        self.assertEqual(charged["pending_bytes"], 0)

    def test_torn_structured_commit_never_settles_and_wait_not_rebilled(self):
        header = records({"messages": [{"role": "system", "content": "s"}]},
                         start("r1", "run"))
        terminal = {"event": {"id": "r1", "kind": "run", "state": "finished", "ok": True,
                              "completion": {"run_index": 0, "output": "original"}},
                    "via": "wait", "output_bytes": 50}
        step = {"from": 1, "messages": [], "model_ms": 0, "deliveries": [terminal]}
        torn = self.invoke("recover", header + json.dumps(step))
        self.assertTrue(torn["needs_repair"])
        self.assertEqual(torn["lost"]["messages"][0]["background_id"], "r1")
        full = self.invoke("recover", header + records(step))
        self.assertFalse(full["needs_repair"])
        self.assertEqual(full["lost"]["deliveries"], [])
        self.assertEqual(full["pending_bytes"], 0)
        self.assertIn("unrepaired", self.invoke("recover", header + "{\n" + records(step), ok=False))
        repaired = self.invoke("recover", header + "{\n" + records({"repair": True}, step))
        self.assertEqual(repaired["lost"]["deliveries"], [])


if __name__ == "__main__":
    unittest.main()
