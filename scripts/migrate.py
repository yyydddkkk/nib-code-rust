#!/usr/bin/env python3
"""One reviewed migration slice at a time, against a pinned Zig revision."""
import argparse
import fnmatch
import json
from datetime import datetime, timezone
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]


class Migration:
    def __init__(self, root=ROOT):
        self.root = root
        self.plan = self.read("migration/plan.json")
        self.progress = self.read("migration/progress.json")
        self.baseline = self.plan["baseline"]
        self.reference = (root / self.baseline["repository"]).resolve()
        self.tasks = self.plan["tasks"]
        self.accepted = self.progress["accepted"]
        ids = [t["id"] for t in self.tasks]
        if len(ids) != len(set(ids)) or list(self.accepted) != ids[:len(self.accepted)]:
            raise ValueError("progress must be an ordered prefix of unique migration tasks")
        if self.progress["baseline"] != self.baseline["commit"]:
            raise ValueError("progress baseline does not match plan")

    def read(self, path):
        return json.loads((self.root / path).read_text())

    def git(self, *args):
        return subprocess.check_output(["git", "-C", str(self.reference), *args], text=True).splitlines()

    def inventory(self):
        files = self.git("ls-tree", "-r", "--name-only", self.baseline["commit"])
        source = {p for p in files if p.startswith(("src/", "third_party/")) or p in ("build.zig", "build.zig.zon")}
        tests = {Path(p).name for p in files if fnmatch.fnmatchcase(p, "tests/test_*.py")}
        patterns = [p for t in self.tasks for p in t["source"]]
        mapped = {p for p in source if any(fnmatch.fnmatchcase(p, pattern) for pattern in patterns)}
        mapped_tests = {p for t in self.tasks for p in t["reference_tests"]}
        if source != mapped or tests != mapped_tests:
            raise ValueError(f"unmapped source: {sorted(source - mapped)}; unmapped tests: {sorted(tests - mapped_tests)}; unknown tests: {sorted(mapped_tests - tests)}")
        return len(source), len(tests)

    def current(self):
        return next((t for t in self.tasks if t["id"] not in self.accepted), None)

    def status(self):
        sources, tests = self.inventory()
        print(f"Zig baseline {self.baseline['version']} · {self.baseline['commit'][:12]}")
        print(f"Inventory: {sources} source/build files, {tests} reference test scripts mapped")
        print(f"Accepted: {len(self.accepted)}/{len(self.tasks)} slices (not a LOC or feature percentage)")
        for task in self.tasks:
            state = "accepted" if task["id"] in self.accepted else "next" if task == self.current() else "pending"
            print(f"  {state:8} {task['id']} · {task['title']}")

    def prompt(self, task):
        paths = "\n".join(f"- {p}" for p in task["source"]) or "- All accepted slices"
        tests = "\n".join(f"- tests/{p}" for p in task["reference_tests"]) or "- All baseline tests and platform-specific checks"
        return f"""Migrate exactly one nib Rust slice: {task['id']} — {task['title']}.
Target repository: {self.root}
Read AGENTS.md and migration/README.md. Keep the existing Rust implementation working.
Zig reference: {self.reference}
Pinned reference commit: {self.baseline['commit']}
Read reference files with git -C <reference> show <commit>:<path>; never modify the reference repository or live nib credentials/configuration.

Scope: {task['scope']}
Reference sources (globs):
{paths}
Reference tests:
{tests}

Implement an equivalent, offline acceptance suite at {task['gate']}. It must exercise the slice's behavior against the Rust binary specified by NIB_TEST_BIN (or target/debug/nib). Preserve the relevant original assertions, including failure paths; document any unmigrated assertions and stop rather than claiming parity. Use isolated temporary homes/workspaces, local fixtures and mock providers. Do not contact real endpoints in tests. Keep related implementation and test edits in this target repository. Do not alter the migration plan, progress, or gate runner to obtain a pass.
Run python3 scripts/migrate.py check. Report changed files, tests and remaining gaps. Do not mark the slice accepted or begin another slice; maintainer review is separate.
"""

    def command(self, args, env=None):
        print("+ " + " ".join(map(str, args)), flush=True)
        subprocess.run(args, cwd=self.root, env=env, check=True)

    def check(self, task):
        import os
        self.inventory()
        gates = [t["gate"] for t in self.tasks if t["id"] in self.accepted or t == task]
        missing = [p for p in gates if not (self.root / p).is_file()]
        if missing:
            raise ValueError("missing parity gate(s): " + ", ".join(missing))
        build_env = dict(os.environ, CARGO_TARGET_DIR=str(self.root / "target"))
        self.command(["cargo", "fmt", "--check"], build_env)
        self.command(["cargo", "clippy", "--locked", "--all-targets", "--", "-D", "warnings"], build_env)
        self.command(["cargo", "test", "--locked"], build_env)
        self.command(["cargo", "build", "--locked"], build_env)
        binary = self.root / "target" / "debug" / ("nib.exe" if sys.platform == "win32" else "nib")
        env = dict(os.environ, NIB_TEST_BIN=str(binary), NO_PROXY="localhost,127.0.0.1,::1", NIB_API_KEY="", NIB_BASE_URL="", NIB_MODEL="")
        self.command([sys.executable, "tests/test_loop.py"], env)
        self.command([sys.executable, "tests/test_migration.py"], env)
        for gate in gates:
            self.command([sys.executable, gate], env)
        print(f"Local checks passed for {task['id']}; not yet accepted.")

    def accept(self, task, note):
        if task != self.current() or not note.strip():
            raise ValueError("accept requires the current slice and a nonempty review note")
        self.check(task)
        self.accepted[task["id"]] = {"review": note.strip(), "accepted_at": datetime.now(timezone.utc).isoformat()}
        path = self.root / "migration/progress.json"
        temporary = path.with_suffix(".tmp")
        temporary.write_text(json.dumps(self.progress, indent=2) + "\n")
        temporary.replace(path)
        print(f"Accepted {task['id']}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    subs = parser.add_subparsers(dest="action", required=True)
    for action in ("status", "next", "check"):
        subs.add_parser(action)
    accept = subs.add_parser("accept", help="rerun checks and record explicit maintainer review")
    accept.add_argument("--review", required=True)
    loop = subs.add_parser("loop", help="hand off one slice, then validate it; never auto-accept")
    loop.add_argument("--agent", type=Path, help="explicit existing nib executable to run one migration Turn")
    args = parser.parse_args()
    migration = Migration()
    if args.action == "status":
        migration.status()
        return
    migration.inventory()
    task = migration.current()
    if task is None:
        print("All slices are accepted. See migration/progress.json.")
        return
    if args.action == "next":
        print(migration.prompt(task))
    elif args.action == "check":
        migration.check(task)
    elif args.action == "accept":
        migration.accept(task, args.review)
    elif args.action == "loop":
        prompt = migration.prompt(task)
        if args.agent:
            agent = args.agent.expanduser().resolve(strict=True)
            print(f"Starting one migration Turn: {task['id']}", flush=True)
            subprocess.run([str(agent), "ask", "-"], input=prompt, text=True, cwd=migration.root, check=True)
            updated = Migration()
            if updated.plan != migration.plan or updated.progress != migration.progress:
                raise ValueError("migration state changed during the Turn; review required")
            migration = updated
        else:
            print(prompt)
            if input("Implement this slice, then press Enter to validate (Ctrl+C to stop): ").strip():
                raise ValueError("validation canceled")
        migration.check(task)
        print("Review the implementation and reference tests. Run accept --review '<evidence>' to advance.")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.CalledProcessError, EOFError) as exc:
        print(f"Migration stopped: {exc}", file=sys.stderr)
        sys.exit(1)
    except KeyboardInterrupt:
        sys.exit(130)
