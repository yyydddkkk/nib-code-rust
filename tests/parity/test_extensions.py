"""Offline metadata and Session contracts with isolated local fixtures."""
import json
import os
from pathlib import Path
import subprocess
import sys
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

    def diagnostic(self, *args, ok=True):
        result = subprocess.run([str(BIN), "extensions", *map(str, args)], cwd=self.project,
                                env=self.env, capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode == 0, ok, result.stdout + result.stderr)
        if ok:
            return result.stdout
        self.assertEqual(result.stdout, "")
        return result.stderr

    def test_catalog_diagnostics_without_enabling_or_execution(self):
        self.assertEqual(self.diagnostic("catalog", self.data), "No plugins installed.\n")
        package = self.package({"name": "example", "hooks": {}, "unsafe\n\x1b": True})
        self.write(package / ".mcp.json", '{"local":{"command":"fixture-not-executed"}}')
        self.write(self.data / "plugins/installed/broken", str(self.root))
        listing = self.diagnostic("catalog", self.data)
        self.assertIn("broken · off · unavailable: InvalidPluginPath", listing)
        self.assertIn("example · off · 1 skill · 1 command · 1 MCP server", listing)
        self.assertIn("Unsupported: hooks", listing)
        self.assertIn(r"Unsupported: unsafe\n\u{1b}", listing)
        self.assertNotIn("\x1b", listing)
        self.assertNotIn("fixture-not-executed", listing)
        self.assertFalse((self.data / "config.toml").exists())
        self.assertEqual(self.snapshot()["skills"], [])
        self.settings("[plugins]\nexample = true\nmissing = true\n")
        listing = self.diagnostic("catalog", self.data)
        self.assertIn("example · on", listing)
        self.assertIn("missing · on · unavailable:", listing)
        self.assertIn("Applies to new sessions.", listing)
        self.assertFalse((self.data / "mcp").exists())

    def test_validate_frozen_snapshot_without_source_files(self):
        skill = self.write(self.project / ".nib/skills/example/SKILL.md",
                           "---\ndescription: Example\n---\nFixture body")
        self.settings("[skills]\nexample = true\nmissing = true\n")
        snapshot = self.snapshot()
        path = self.write(self.root / "snapshot.json", json.dumps(snapshot))
        skill.unlink()
        (self.data / "config.toml").unlink()
        text = self.diagnostic("validate", path)
        self.assertIn("Skills: 1 on · 1 found · 1 missing · 0 skipped", text)
        self.assertIn("MCP: 0 declared (not connected)", text)
        snapshot["indexed"].append("missing")
        self.write(path, json.dumps(snapshot))
        self.assertIn("Invalid indexed skill", self.diagnostic("validate", path, ok=False))
        self.write(path, " " * (16 * 1024 * 1024 + 1))
        self.assertIn("FileTooLarge", self.diagnostic("validate", path, ok=False))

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

    def test_mcp_collision_does_not_bypass_toml_validation(self):
        prefix = '[mcp]\nx = true\n[mcp.x]\ncommand = "fixture-not-executed"\n'
        for suffix in ('[mcp]\ny = false\n', '[mcp.x]\ncommand = "second"\n',
                       'env = ["BAD=value"]\n', 'args = [1]\n', 'token = "private"\n',
                       '[limits]\nmax_steps = 1\nmax_steps = 2\n'):
            with self.subTest(suffix=suffix):
                self.settings(prefix + suffix)
                error = self.snapshot(ok=False)
                self.assertIn("config.toml:", error)
                self.assertNotIn("private", error)
        self.assertFalse((self.data / "mcp").exists())

    def test_unavailable_package_only_fails_when_enabled(self):
        self.package()
        self.write(self.data / "plugins/installed/example", str(self.root))
        self.settings("[plugins]\nexample = false\n")
        self.assertEqual(self.snapshot()["enabled_plugins"], [])
        self.settings("[plugins]\nexample = true\n")
        self.assertIn("InvalidPluginPath", self.snapshot(ok=False))


sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import test_loop


class SessionExtensions(unittest.TestCase):
    tearDown = test_loop.LoopTest.tearDown
    invoke = test_loop.LoopTest.invoke
    write = Extensions.write
    settings = Extensions.settings
    package = Extensions.package

    def setUp(self):
        test_loop.LoopTest.setUp(self)
        self.data = Path(self.env["NIB_HOME"])
        self.env.update(NIB_PROVIDER="chat_completions", CODEX_HOME=str(self.tmp / "codex"),
                        FIXTURE_TOKEN="synthetic-not-for-log")
        self.data.mkdir()
        self.project = self.cwd
        (self.project / ".git").mkdir()

    def ask(self, prompt, *options):
        self.replies.append(test_loop.answer("done"))
        before = len(self.requests)
        result = self.invoke("ask", "--json", *options, prompt)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(len(self.requests), before + 1)
        events = [json.loads(line) for line in result.stdout.splitlines()]
        session = events[0]["start"]["session_id"]
        records = [json.loads(line) for line in self.path(session).read_text().splitlines()]
        request = self.requests[-1][2]
        self.assertEqual([t["function"]["name"] for t in request["tools"]], ["run", "rerun"])
        return request["messages"], records, session

    def path(self, session):
        return self.data / "sessions" / (session + ".jsonl")

    def test_standalone_mcp_config_reaches_session_without_execution(self):
        text = ('[mcp.local] # disabled\r\ncommand = "fixture-not-executed"\r\n'
                '[mcp] # switches\r\nlocal = false\r\nremote = true # keep\r\n'
                '[mcp.remote]\r\nurl = "https://example.invalid/mcp"\r\n'
                'header_env = "FIXTURE_TOKEN"\r\n')
        path = self.data / "config.toml"
        path.write_bytes(text.encode())
        messages, records, _ = self.ask("plain")
        servers = records[0]["mcp_servers"]
        self.assertEqual([s["id"] for s in servers], ["remote"])
        self.assertEqual(servers[0]["header_env"], "FIXTURE_TOKEN")
        self.assertNotIn(self.env["FIXTURE_TOKEN"], json.dumps(records))
        self.assertNotIn("example.invalid", json.dumps(messages))
        self.assertEqual(path.read_bytes(), text.encode())
        self.assertFalse((self.data / "mcp").exists())

    def test_selected_index_and_frozen_resume(self):
        self.write(self.project / "AGENTS.md", "PROJECT-INSTRUCTIONS")
        bare, _, _ = self.ask("plain")
        skill = self.write(self.project / ".nib/skills/example/SKILL.md",
                           "---\ndescription: Example <task>\n---\nFULL-BODY")
        self.write(self.project / ".nib/skills/manual/SKILL.md",
                   "---\ndescription: Manual description\ndisable-model-invocation: true\n---\nMANUAL-BODY")
        self.write(self.project / ".nib/skills/invalid/SKILL.md", "---\nname: invalid\n---")
        self.assertEqual(self.ask("plain")[0], bare)
        self.settings("[skills]\nexample = false\n")
        self.assertEqual(self.ask("plain")[0], bare)
        self.settings("[skills]\nexample = true\nmissing = true\nmanual = true\n")
        messages, records, session = self.ask("plain")
        system = messages[0]["content"]
        self.assertLess(system.index("PROJECT-INSTRUCTIONS"), system.index("<available_skills>"))
        self.assertIn("Example &lt;task&gt;", system)
        self.assertIn(str(skill), system)
        for marker in ("FULL-BODY", "Manual description", "MANUAL-BODY"):
            self.assertNotIn(marker, system)
        # The base Run prompt already documents tools.read. Enabling extensions
        # must preserve that prompt verbatim and add only the frozen index.
        base = bare[0]["content"]
        self.assertEqual(system.count("tools.read"), base.count("tools.read"))
        self.assertEqual(system, base + (
            "\n\nThe following skill descriptions are selected by the user. Skill bodies are "
            "available only when the user explicitly mentions $name or invokes an enabled "
            "package entry. Host reads and execution are unavailable.\n\n"
            "<available_skills>\n  <skill>\n    <name>example</name>\n"
            "    <description>Example &lt;task&gt;</description>\n"
            f"    <location>{skill}</location>\n  </skill>\n</available_skills>"))
        header = records[0]
        summary = header["skills"]
        self.assertEqual((summary["count"], summary["found"], summary["missing"]), (1, 2, 1))
        self.assertEqual({d["reason"] for d in summary["skipped"]},
                         {"MissingDescription", "disable-model-invocation"})
        self.assertNotIn("FULL-BODY", json.dumps(header))
        self.assertEqual(header["extensions"]["indexed"], ["example"])
        skill.unlink()
        self.settings("[skills]\nexample = false\n")
        self.write(self.project / ".nib/skills/new/SKILL.md",
                   "---\ndescription: New\n---\nNEW-BODY")
        resumed, resumed_records, _ = self.ask("$new $example", "--resume", session)
        self.assertEqual(resumed[0], messages[0])
        self.assertEqual(resumed[-1]["content"], "$new $example")
        self.assertEqual(resumed_records[0], header)
        self.assertEqual(self.ask("plain")[0], bare)

    def test_explicit_mentions_commit_body_and_replay_without_read(self):
        skill = self.write(self.project / ".nib/skills/release/SKILL.md",
                           "---\r\nname: release\r\ndescription: Ship it\r\n"
                           "disable-model-invocation: true\r\n---\r\nRELEASE-BODY")
        plain, _, _ = self.ask("prepare $FOO $HOME x$release $release-other")
        self.assertEqual(plain[-1]["content"], "prepare $FOO $HOME x$release $release-other")
        messages, records, session = self.ask("prepare with $release, $release")
        content = messages[-1]["content"]
        self.assertTrue(content.startswith("prepare with $release, $release\n\n"))
        self.assertEqual(content.count('<skill name="release"'), 1)
        self.assertIn(f'location="{skill}"', content)
        self.assertIn("RELEASE-BODY", content)
        self.assertNotIn("description: Ship it", content)
        self.assertNotIn("Ship it", messages[0]["content"])
        self.assertEqual(records[1]["messages"][0]["content"], content)
        self.assertFalse((self.data / "config.toml").exists())
        skill.unlink()
        resumed, _, _ = self.ask("again", "--resume", session)
        self.assertEqual(resumed[1]["content"], content)
        self.assertEqual(resumed[-1]["content"], "again")

    def test_package_selection_and_snapshot_after_reinstall(self):
        package = self.package()
        marker = self.tmp / "must-not-exist"
        self.write(package / "commands/check.md",
                   f"Check $ARGUMENTS in ${{CLAUDE_PLUGIN_ROOT}}. !`touch {marker}`")
        self.write(package / ".mcp.json", json.dumps({
            "local": {"command": "fixture-not-executed", "env": {"TOKEN": "${FIXTURE_TOKEN}"}}}))
        bare, _, _ = self.ask("$example:review")
        self.assertEqual(bare[-1]["content"], "$example:review")
        self.settings("[plugins]\nexample = true\n")
        messages, records, session = self.ask("/example:check one two")
        system = messages[0]["content"]
        self.assertIn("example:review", system)
        self.assertNotIn("example:check", system)
        self.assertNotIn("Review fixture body", system)
        self.assertIn(f"Check one two in {package}", messages[-1]["content"])
        self.assertNotIn("$ARGUMENTS", messages[-1]["content"])
        self.assertFalse(marker.exists())
        header = records[0]
        self.assertEqual(len(header["plugin_skills"]), 2)
        self.assertEqual(header["mcp_servers"][0]["env_bindings"], {"TOKEN": "${FIXTURE_TOKEN}"})
        self.assertNotIn(self.env["FIXTURE_TOKEN"], json.dumps(records))
        self.assertNotIn("fixture-not-executed", json.dumps(messages))
        self.assertFalse((self.data / "mcp").exists())
        self.assertIn("Check $ARGUMENTS", self.ask("$example:check")[0][-1]["content"])
        (self.data / "plugins/installed/example").unlink()
        replacement = self.data / "plugins/store" / ("b" * 32)
        self.write(replacement / ".claude-plugin/plugin.json", '{"name":"example"}')
        self.write(replacement / "skills/review/SKILL.md",
                   "---\ndescription: Changed\n---\nNEW-BODY")
        self.write(self.data / "plugins/installed/example", str(replacement))
        self.settings("[plugins]\nexample = false\n")
        resumed, resumed_records, _ = self.ask("$example:review", "--resume", session)
        self.assertEqual(resumed[0], messages[0])
        self.assertIn("Review fixture body", resumed[-1]["content"])
        self.assertNotIn("NEW-BODY", resumed[-1]["content"])
        self.assertEqual(resumed_records[0], header)
        fresh, _, _ = self.ask("$example:review")
        self.assertEqual(fresh, bare)
        self.replies.extend([test_loop.answer("old"), test_loop.answer("new")])
        result = self.invoke("--resume", session, text="$example:review\n/new\n$example:review\n/quit\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        old, new = [r[2]["messages"] for r in self.requests[-2:]]
        self.assertIn("Review fixture body", old[-1]["content"])
        self.assertEqual(new, bare)
        self.assertFalse(marker.exists())

    def test_legacy_header_does_not_discover_extensions_on_resume(self):
        messages, records, session = self.ask("plain")
        del records[0]["extensions"]
        self.path(session).write_text("".join(json.dumps(r) + "\n" for r in records))
        self.write(self.project / ".nib/skills/new/SKILL.md",
                   "---\ndescription: New\n---\nNEW-BODY")
        self.settings("[skills]\nnew = true\n")
        resumed, _, _ = self.ask("$new", "--resume", session)
        self.assertEqual(resumed[0], messages[0])
        self.assertEqual(resumed[-1]["content"], "$new")


if __name__ == "__main__":
    unittest.main()
