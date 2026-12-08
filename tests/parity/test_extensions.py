"""Offline metadata contracts, exercised through the worktree's explicit diagnostic CLI."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

BIN = Path(os.environ.get("NIB_TEST_BIN", Path(__file__).resolve().parents[2] / "target/debug/nib")).resolve()


class Extensions(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="nib-extensions-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.home = self.root / "home"
        self.data = self.root / "nib"
        self.codex = self.root / "codex"
        self.project = self.root / "project"
        for path in (self.home, self.data, self.codex, self.project):
            path.mkdir()
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(
            ("NIB_", "CODEX_", "OPENAI_", "ANTHROPIC_", "DEEPSEEK_", "XAI_"))}
        self.env.update(HOME=str(self.home), USERPROFILE=str(self.home),
                        NIB_HOME=str(self.data), CODEX_HOME=str(self.codex),
                        FIXTURE_TOKEN="synthetic-value-not-in-snapshot")

    def write(self, path, text):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        return path

    def settings(self, text):
        self.write(self.data / "config.toml", text)

    def invoke(self, *args, ok=True):
        result = subprocess.run([str(BIN), "extensions", *map(str, args)], cwd=self.project,
                                env=self.env, capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode == 0, ok, result.stdout + result.stderr)
        if ok:
            return json.loads(result.stdout)
        self.assertEqual(result.stdout, "")
        return result.stderr

    def snapshot(self, ok=True):
        return self.invoke("snapshot", self.data, self.home, self.project, ok=ok)

    def package(self, manifest=None):
        package = self.data / "plugins/store" / ("a" * 32)
        self.write(package / ".claude-plugin/plugin.json", json.dumps(
            manifest or {"name": "example", "defaultEnabled": True}))
        self.write(package / "skills/review/SKILL.md",
                   "---\nname: review\ndescription: Plugin review workflow\n---\nReview fixture body.")
        self.write(package / "commands/check.md", "Check $ARGUMENTS")
        self.write(self.data / "plugins/installed/example", str(package) + "\n")
        return package

    def test_default_off_override_and_diagnostics(self):
        roots = [self.home / ".agents/skills", self.data / "skills",
                 self.project / ".agents/skills", self.project / ".nib/skills"]
        self.assertEqual(self.snapshot()["skills"], [])
        for n, root in enumerate(roots):
            self.write(root / "example/SKILL.md", f"---\ndescription: Version {n}\n---\nFull instructions")
        self.write(roots[-1] / ".hidden/SKILL.md", "---\ndescription: hidden\n---")
        self.write(roots[-1] / "loose.md", "---\ndescription: loose\n---")
        self.write(roots[-1] / "bad/SKILL.md", "---\nname: invalid\n---")
        self.write(roots[-1] / "manual/SKILL.md",
                   "---\ndescription: Manual\ndisable-model-invocation: true\n---")
        self.write(roots[-1] / "large/SKILL.md", "x" * (64 * 1024 + 1))
        self.assertEqual(self.snapshot()["indexed"], [])
        self.settings("[skills]\nexample = false\n")
        self.assertEqual(self.snapshot()["indexed"], [])
        self.settings("[skills]\nexample = true\nmanual = true\nmissing = true\n")
        snapshot = self.snapshot()
        self.assertEqual(snapshot["indexed"], ["example"])
        self.assertEqual(snapshot["missing"], ["missing"])
        self.assertEqual([s["name"] for s in snapshot["skills"]], ["example", "manual"])
        self.assertEqual(snapshot["skills"][0]["description"], "Version 3")
        self.assertEqual({d["reason"] for d in snapshot["skipped"]},
                         {"MissingDescription", "FileTooLarge", "disable-model-invocation"})
        self.assertNotIn("Full instructions", json.dumps(snapshot))

    def test_native_symlink_discovery(self):
        target = self.root / "target"
        self.write(target / "SKILL.md", "---\ndescription: linked\n---\n")
        skills = self.project / ".nib/skills"
        skills.mkdir(parents=True)
        (skills / "link").symlink_to(target, target_is_directory=True)
        snapshot = self.snapshot()
        self.assertEqual(snapshot["skills"][0]["name"], "link")
        self.assertEqual(snapshot["skills"][0]["description"], "linked")

    def test_default_off_and_package_gate(self):
        package = self.package()
        self.write(package / ".mcp.json", json.dumps({"mcpServers": {"local": {
            "command": "fixture-not-executed", "args": ["${CLAUDE_PLUGIN_ROOT}/data.json"],
            "env": {"TOKEN": "${FIXTURE_TOKEN}"}}}}))
        self.write(package / "data.json", '{"fixture":true}')
        self.write(package / "hooks/hooks.json", '{"hooks":[]}')
        off = self.snapshot()
        self.assertEqual(off["installed"], ["example"])
        self.assertEqual(off["skills"], [])
        self.assertEqual(off["servers"], [])
        self.settings("[plugins]\nexample = true\n")
        snap = self.snapshot()
        self.assertEqual(snap["indexed"], ["example:review"])
        self.assertEqual([s["name"] for s in snap["skills"]], ["example:check", "example:review"])
        self.assertTrue(snap["skills"][0]["command"])
        self.assertTrue(snap["skills"][0]["disabled"])
        self.assertIn("hooks", snap["enabled_plugins"][0]["unsupported"])
        server = snap["servers"][0]
        self.assertEqual(server["id"], "example__local")
        self.assertEqual(server["args"], [str(package / "data.json")])
        self.assertEqual(server["env_bindings"], {"TOKEN": "${FIXTURE_TOKEN}"})
        self.assertNotIn(self.env["FIXTURE_TOKEN"], json.dumps(snap))
        self.assertFalse((self.data / "mcp").exists())
        self.settings("[plugins]\nexample = false\n")
        self.assertEqual(self.snapshot(), off)

    def test_custom_paths_and_duplicate_mcp_files(self):
        package = self.package({"name": "example", "commands": ["extra/test.md", "./extra/test.md"],
                                "mcpServers": ["./.mcp.json", "././.mcp.json"]})
        self.write(package / "extra/test.md", "Custom command")
        self.write(package / ".mcp.json", '{"local":{"command":"fixture"}}')
        manifest = self.invoke("manifest", package)
        self.assertEqual([s["name"] for s in manifest["skills"]],
                         ["example:check", "example:review", "example:test"])
        self.assertEqual(len(manifest["servers"]), 1)
        self.write(package / ".claude-plugin/plugin.json", json.dumps(
            {"name": "example", "mcpServers": {"local": {"command": "other"}}}))
        self.assertIn("PluginMcpNameConflict", self.invoke("manifest", package, ok=False))
        self.write(package / ".mcp.json", '"./.mcp.json"')
        self.assertIn("PluginMcpNesting", self.invoke("manifest", package, ok=False))

    def test_unsupported_mcp_is_not_admitted(self):
        package = self.package()
        self.write(package / ".mcp.json", json.dumps({
            "bad": {"command": "fixture", "headers": {"X": "Y"}},
            "bad2": {"url": "https://user:synthetic@example.invalid/mcp"},
            "bad3": {"command": "fixture", "env": {"TOKEN": "${BAD-NAME}"}},
            "good": {"url": "https://example.invalid/mcp", "type": "http"}}))
        self.settings("[plugins]\nexample = true\n")
        snapshot = self.snapshot()
        self.assertEqual([s["id"] for s in snapshot["servers"]], ["example__good"])
        warnings = snapshot["enabled_plugins"][0]["unsupported"]
        for name in ["bad", "bad2", "bad3"]:
            self.assertTrue(any(w.startswith(f"MCP {name}:") for w in warnings), warnings)
        self.settings('[plugins]\nexample = true\n[mcp.example__good]\ncommand = "fixture"\n')
        self.assertIn("PluginMcpNameConflict", self.snapshot(ok=False))

    def test_rejects_escaping_paths_invalid_names_and_namespace_collision(self):
        package = self.package({"name": "../example"})
        self.assertIn("InvalidPluginName", self.invoke("manifest", package, ok=False))
        manifest = package / ".claude-plugin/plugin.json"
        outside = self.write(self.root / "outside.md", "outside")
        for path in (str(outside), "../../../outside.md"):
            self.write(manifest, json.dumps({"name": "example", "commands": path}))
            self.assertIn("InvalidPluginPath", self.invoke("manifest", package, ok=False))
        (package / "link.md").symlink_to(outside)
        self.write(manifest, '{"name":"example","commands":"link.md"}')
        self.assertIn("InvalidPluginPath", self.invoke("manifest", package, ok=False))
        self.write(manifest, '{"name":"example"}')
        self.write(package / "skills/review/SKILL.md", "---\nname: bad:name\ndescription: d\n---")
        self.assertIn("InvalidPluginSkillName", self.invoke("manifest", package, ok=False))
        self.write(package / "skills/review/SKILL.md", "---\nname: check\ndescription: d\n---")
        self.assertIn("PluginSkillNameConflict", self.invoke("manifest", package, ok=False))

    def test_standalone_mcp_explicit_switches(self):
        self.settings('[mcp]\nlocal = false\nremote = true\n[mcp.local]\ncommand = "fixture"\n'
                      '[mcp.remote]\nurl = "https://example.invalid/mcp"\nheader_env = "FIXTURE_TOKEN"\n')
        snap = self.snapshot()
        self.assertEqual([s["id"] for s in snap["servers"]], ["remote"])
        self.assertEqual(snap["servers"][0]["header_env"], "FIXTURE_TOKEN")
        self.assertNotIn(self.env["FIXTURE_TOKEN"], json.dumps(snap))
        self.assertFalse((self.data / "mcp").exists())
        self.settings('[mcp]\nremote = "true"\n')
        self.assertIn("Enablement must be a boolean", self.snapshot(ok=False))

    def test_unavailable_package_only_fails_when_enabled(self):
        self.package()
        self.write(self.data / "plugins/installed/example", str(self.root))
        self.settings("[plugins]\nexample = false\n")
        self.assertEqual(self.snapshot()["enabled_plugins"], [])
        self.settings("[plugins]\nexample = true\n")
        self.assertIn("InvalidPluginPath", self.snapshot(ok=False))


if __name__ == "__main__":
    unittest.main()
