"""Offline PTY coverage for explicit package skill mentions."""
import json
import os
from pathlib import Path
import unittest

from test_tui import answer, fixture


def write(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)


def package(home, name, key):
    store = home / "plugins/store" / (key * 32)
    write(store / ".claude-plugin/plugin.json", json.dumps({"name": name}))
    write(store / "skills/review/SKILL.md",
          f"---\ndescription: {name} manual review\ndisable-model-invocation: true\n---\n"
          f"{name} body at ${{CLAUDE_PLUGIN_ROOT}}")
    write(store / "commands/check.md", "---\ndescription: Check package\n---\nCheck $ARGUMENTS")
    write(home / "plugins/installed" / name, f"{store}\n")
    return store


@unittest.skipUnless(os.name == "posix", "PTY fixtures require POSIX")
class PluginCompletionTest(unittest.TestCase):
    def test_native_first_then_enabled_package_and_expanded_request(self):
        with fixture([answer("package review complete")], vision=False) as (t, root, requests):
            home = Path(t.env["NIB_HOME"])
            store = package(home, "demo", "a")
            package(home, "hidden", "b")
            for name in ("zulu", "echo"):
                write(root / f".nib/skills/{name}/SKILL.md",
                      f"---\ndescription: Native {name}\n---\nNative body")
            config = home / "config.toml"
            before = config.read_bytes() + b"[plugins]\ndemo = true\nhidden = false\n"
            config.write_bytes(before)
            # Expansion uses the Session's frozen inventory, not the live menu.
            t.send("/new\r")
            t.expect("new session ")
            t.send("check $")
            t.expect("demo manual review")
            menu = "\n".join(t.rows())
            self.assertLess(menu.index("Native echo"), menu.index("Native zulu"))
            self.assertLess(menu.index("Native zulu"), menu.index("demo:check"))
            self.assertNotIn("hidden:", menu)
            self.assertNotIn("body at", menu)
            t.send("DEMO:Re")
            t.expect("check $DEMO:Re")
            t.expect("demo:review")
            self.assertFalse(t.shown("demo:check"))
            t.send("\r")
            t.expect("check $demo:review ")
            self.assertEqual(requests, [])
            self.assertEqual(config.read_bytes(), before)
            t.send("now\r")
            t.expect("package review complete")
            request, = requests
            messages = request["messages"]
            self.assertNotIn("demo:review", json.dumps(messages[:-1]))
            prompt = messages[-1]["content"]
            self.assertTrue(prompt.startswith("check $demo:review now"), prompt)
            location = store / "skills/review/SKILL.md"
            self.assertIn(f'<skill name="demo:review" location="{location}">\n'
                          f'demo body at {store}\n</skill>', prompt)
            self.assertNotIn("hidden:", json.dumps(messages))
            self.assertEqual(config.read_bytes(), before)

    def test_unavailable_enabled_package_keeps_native_completion(self):
        with fixture([], vision=False) as (t, root, requests):
            home = Path(t.env["NIB_HOME"])
            write(root / ".nib/skills/local/SKILL.md", "---\ndescription: Local only\n---\n")
            config = home / "config.toml"
            before = config.read_bytes() + b"[plugins]\nmissing = true\n"
            config.write_bytes(before)
            t.send("$lo")
            t.expect("Local only")
            t.send("\t")
            t.expect("$local ")
            self.assertEqual(requests, [])
            self.assertEqual(config.read_bytes(), before)


if __name__ == "__main__":
    unittest.main()
