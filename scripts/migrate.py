#!/usr/bin/env python3
"""One reviewed migration slice at a time, against a pinned Zig revision."""
import argparse
import fnmatch
import json
import os
import re
import tempfile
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
        self.reference = self.reference_path()
        self.tasks = self.plan["tasks"]
        self.accepted = self.progress["accepted"]
        ids = [t["id"] for t in self.tasks]
        if len(ids) != len(set(ids)) or list(self.accepted) != ids[:len(self.accepted)]:
            raise ValueError("progress must be an ordered prefix of unique migration tasks")
        if self.progress["baseline"] != self.baseline["commit"]:
            raise ValueError("progress baseline does not match plan")
        self.order = {task_id: i for i, task_id in enumerate(ids)}
        gates = [t["gate"] for t in self.tasks]
        for gate in gates:
            self.local_path(gate)
        if len(gates) != len(set(gates)):
            raise ValueError("duplicate parity gate paths")
        case_map = self.read("migration/cases.json")
        if not isinstance(case_map, dict) or case_map.get("baseline") != self.baseline["commit"]:
            raise ValueError("cases baseline does not match plan")
        self.cases = case_map.get("cases")
        if not isinstance(self.cases, list):
            raise ValueError("cases must be a list")
        self.validate_cases()

    def reference_path(self):
        location = Path(self.baseline["repository"])
        candidate = (self.root / location).resolve()
        if candidate.exists() or location.is_absolute():
            return candidate
        # The Zig checkout is also named nibcode on some development hosts.
        # Only relocate the configured sibling; the pinned inventory still
        # has to match exactly.
        def renamed(path):
            return path.with_name("nibcode") if location == Path("../nib-code") else path

        alternate = renamed(candidate)
        if alternate.exists():
            return alternate
        if not (self.root / ".git").is_file():
            return candidate
        # Linked worktrees may live anywhere, while the configured Zig
        # reference remains beside the primary checkout. Resolve the common
        # Git directory without inspecting any live nib configuration.
        common = subprocess.check_output(
            ["git", "-C", str(self.root), "rev-parse", "--path-format=absolute", "--git-common-dir"],
            text=True,
        ).strip()
        git_dir = Path(common)
        if git_dir.name == ".git":
            primary = (git_dir.parent / location).resolve()
            if primary.exists():
                return primary
            alternate = renamed(primary)
            if alternate.exists():
                return alternate
            return primary
        return candidate

    @staticmethod
    def relative_path(path):
        if (not isinstance(path, str) or not path
                or any(c in path for c in ("\\", ":", "\0"))
                or any(part in ("", ".", "..") for part in path.split("/"))):
            raise ValueError(f"unsafe relative path: {path!r}")
        return path

    def local_path(self, path):
        local = self.root / self.relative_path(path)
        if not local.resolve().is_relative_to(self.root.resolve()):
            raise ValueError(f"path escapes target repository: {path}")
        return local

    def validate_cases(self):
        seen = set()
        for case in self.cases:
            if not isinstance(case, dict):
                raise ValueError("case must be an object")
            case_id = case.get("id")
            if not isinstance(case_id, str) or not case_id.strip() or case_id in seen:
                raise ValueError(f"invalid or duplicate case id: {case_id!r}")
            seen.add(case_id)
            owner, due = case.get("owner"), case.get("due")
            if any(not isinstance(t, str) or t not in self.order for t in (owner, due)):
                raise ValueError(f"unknown task for case {case_id}: owner={owner}, due={due}")
            if self.order[due] < self.order[owner]:
                raise ValueError(f"case {case_id} is due before its owner")
            self.relative_path(case.get("reference"))
            tests = case.get("tests")
            if not isinstance(tests, list):
                raise ValueError(f"tests must be a list for case {case_id}")
            for test in tests:
                if not isinstance(test, dict):
                    raise ValueError(f"invalid test for case {case_id}")
                path = self.local_path(test.get("path"))
                if path.suffix not in (".rs", ".py"):
                    raise ValueError(f"case {case_id} test must be Rust or Python: {path}")
                symbol = test.get("symbol")
                if not isinstance(symbol, str) or not symbol.strip():
                    raise ValueError(f"missing test symbol for case {case_id}")

    def read(self, path):
        return json.loads((self.root / path).read_text())

    def git(self, *args):
        return subprocess.check_output(["git", "-C", str(self.reference), *args], text=True).splitlines()

    def validate_inventory(self, kind, files, assignments, *, globs=True):
        owners = {}
        for owner, patterns in assignments:
            if not isinstance(owner, str) or owner not in self.order:
                raise ValueError(f"unknown {kind} owner: {owner}")
            if not isinstance(patterns, list):
                raise ValueError(f"{kind} patterns must be a list for {owner}")
            for pattern in patterns:
                self.relative_path(pattern)
                matches = {p for p in files if fnmatch.fnmatchcase(p, pattern)} if globs else files & {pattern}
                if not matches:
                    problem = "stale glob" if globs else "unknown test"
                    raise ValueError(f"{kind}: {problem} {pattern} for {owner}")
                for path in sorted(matches):
                    previous = owners.setdefault(path, owner)
                    if previous != owner:
                        raise ValueError(f"duplicate {kind} owners for {path}: {previous}, {owner}")
        if files - owners.keys():
            raise ValueError(f"unmapped {kind}: {sorted(files - owners.keys())}")

    def inventory(self):
        files = set(self.git("ls-tree", "-r", "--name-only", self.baseline["commit"]))
        source = {p for p in files if p.startswith(("src/", "third_party/")) or p in ("build.zig", "build.zig.zon")}
        test_paths = {p for p in files if fnmatch.fnmatchcase(p, "tests/test_*.py")}
        tests = {Path(p).name for p in test_paths}
        artifacts = {p for p in files if p.startswith(("scripts/", ".github/", "tests/"))
                     or p in ("install.sh", "install.ps1")} - test_paths
        self.validate_inventory("source", source, [(t["id"], t["source"]) for t in self.tasks])
        self.validate_inventory("tests", tests, [(t["id"], t["reference_tests"]) for t in self.tasks], globs=False)
        entries = self.plan.get("artifacts", [])
        if not isinstance(entries, list) or any(not isinstance(e, dict) for e in entries):
            raise ValueError("artifacts must be a list of owner/patterns objects")
        self.validate_inventory("artifacts", artifacts, [(e.get("owner"), e.get("patterns")) for e in entries])
        for case in self.cases:
            if case["reference"] not in files:
                raise ValueError(f"case {case['id']} reference not in pinned baseline: {case['reference']}")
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
        index = self.order[task["id"]]
        due = ", ".join(c["id"] for c in self.cases if self.order[c["due"]] <= index) or "(none)"
        deferred = ", ".join(f"{c['id']} (due {c['due']})" for c in self.cases
                             if self.order[c["owner"]] <= index < self.order[c["due"]]) or "(none)"
        artifacts = "\n".join(f"- {p}" for e in self.plan.get("artifacts", [])
                              if e["owner"] == task["id"] for p in e["patterns"]) or "- None assigned"
        return f"""Migrate exactly one nib Rust slice: {task['id']} — {task['title']}.
Target repository: {self.root}
Read AGENTS.md, migration/README.md and migration/execution-plan.md. Keep the existing Rust implementation working.
Zig reference: {self.reference}
Pinned reference commit: {self.baseline['commit']}
Read reference files with git -C <reference> show <commit>:<path>; never modify the reference repository or live nib credentials/configuration.

Scope: {task['scope']}
Reference sources (globs):
{paths}
Reference tests:
{tests}
Reference artifacts (globs):
{artifacts}
Cases due by this slice: {due}
Deferred cases: {deferred}
Audit the owning slice's reference cases and update migration/cases.json with test evidence and due slices; do not silently drop assertions.

Implement an equivalent, offline acceptance suite at {task['gate']}. It must exercise the slice's behavior against the Rust binary specified by NIB_TEST_BIN (or target/debug/nib). Preserve the relevant original assertions, including failure paths; document any unmigrated assertions and stop rather than claiming parity. Use isolated temporary homes/workspaces, local fixtures and mock providers. Do not contact real endpoints in tests. Keep related implementation and test edits in this target repository. Do not alter the migration plan, progress, or gate runner to obtain a pass.
Run python3 scripts/migrate.py check. Report changed files, tests and remaining gaps. Do not mark the slice accepted or begin another slice; maintainer review is separate.
"""

    def command(self, args, env=None):
        print("+ " + " ".join(map(str, args)), flush=True)
        subprocess.run(args, cwd=self.root, env=env, check=True)

    def check_cases(self, task):
        index = self.order[task["id"]] if task is not None else len(self.tasks)
        for case in self.cases:
            if self.order[case["due"]] > index:
                continue
            if not case["tests"]:
                raise ValueError(f"due case {case['id']} has no tests")
            for test in case["tests"]:
                path = self.local_path(test["path"])
                if not path.is_file():
                    raise ValueError(f"missing test for due case {case['id']}: {test['path']}")
                # This is a mechanical evidence check, not proof of equivalent assertions.
                symbol = re.escape(test["symbol"])
                if not re.search(r"(?<!\w)" + symbol + r"(?!\w)", path.read_text(encoding="utf-8")):
                    raise ValueError(f"missing symbol {test['symbol']} for due case {case['id']} in {test['path']}")

    def test_environment(self, home):
        # Allow only OS/runtime settings, not inherited provider tokens, config
        # overrides, proxy credentials, or Python startup paths.
        keep = {"PATH", "SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT", "LANG", "LC_ALL", "TERM"}
        env = {k: v for k, v in os.environ.items() if k.upper() in keep}
        env.update(HOME=str(home), USERPROFILE=str(home),
                   NO_PROXY="localhost,127.0.0.1,::1",
                   NIB_API_KEY="", NIB_BASE_URL="", NIB_MODEL="")
        for name in ("NIB_HOME", "CODEX_HOME", "CLAUDE_CONFIG_DIR", "XDG_CONFIG_HOME",
                     "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR",
                     "APPDATA", "LOCALAPPDATA", "TMPDIR", "TMP", "TEMP"):
            directory = home / name.lower()
            directory.mkdir()
            env[name] = str(directory)
        return env

    def check(self, task):
        self.inventory()
        gates = [t["gate"] for t in self.tasks if t["id"] in self.accepted or t == task]
        missing = [p for p in gates if not self.local_path(p).is_file()]
        if missing:
            raise ValueError("missing parity gate(s): " + ", ".join(missing))
        self.check_cases(task)
        binary = self.root / "target" / "debug" / ("nib.exe" if sys.platform == "win32" else "nib")
        with tempfile.TemporaryDirectory(prefix="nib-migration-") as temporary:
            env = self.test_environment(Path(temporary))
            # Keep the installed Rust toolchain/cache available to Cargo only.
            build_env = dict(env, CARGO_TARGET_DIR=str(self.root / "target"))
            for name, default in (("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")):
                build_env[name] = os.environ.get(name) or str(Path.home() / default)
            if "RUSTUP_TOOLCHAIN" in os.environ:
                build_env["RUSTUP_TOOLCHAIN"] = os.environ["RUSTUP_TOOLCHAIN"]
            self.command(["cargo", "fmt", "--check"], build_env)
            self.command(["cargo", "clippy", "--locked", "--all-targets", "--", "-D", "warnings"], build_env)
            self.command(["cargo", "test", "--locked"], build_env)
            if sys.platform == "linux" and "tests/parity/test_provider_streaming.py" in gates:
                self.command(["cargo", "test", "--locked", "--bin", "nib",
                              "provider::transport::tests::native_pending_tcp_connect_cancellation_releases_socket",
                              "--", "--ignored", "--exact", "--test-threads=1"], build_env)
            self.command(["cargo", "build", "--locked"], build_env)
            if "tests/parity/test_background.py" in gates:
                self.command(["cargo","build","--locked","--example","background_fixture"],build_env)
            if "tests/parity/test_files.py" in gates:
                self.command(["cargo","build","--locked","--example","file_workflows"],build_env)
            if "tests/parity/test_sandbox_run.py" in gates:
                self.command(["cargo","build","--locked","--example","bench_record","--example","bench_scheduler"], build_env)
            release_gate = "tests/parity/test_cli_release.py"
            if release_gate in gates:
                self.command(["cargo", "build", "--locked", "--release"], build_env)
            for gate in ["tests/test_loop.py", "tests/test_migration.py", *gates]:
                # Archive validation must test the actual stripped release artifact,
                # not a potentially oversized debug executable.
                gate_binary = (binary.parent.parent / "release" / binary.name
                               if gate == release_gate else binary)
                gate_env = dict(env, NIB_TEST_BIN=str(gate_binary))
                if sys.platform == "linux" and gate == "tests/parity/test_platform_process.py":
                    # Only the installed compiler directory, mounted read-only
                    # by the isolated local-command fixture. No toolchain home
                    # configuration, cache or ambient credentials enter the test.
                    try:
                        cargo = subprocess.check_output(["rustup","which","cargo"],cwd=self.root,env=build_env,
                                                        text=True,stderr=subprocess.DEVNULL,timeout=10).strip()
                        toolchain = Path(cargo).resolve(strict=True).parent.parent
                        if (toolchain/"bin/rustc").is_file() and (toolchain/"lib/rustlib").is_dir():
                            gate_env["NIB_TEST_LOCAL_RUST_TOOLCHAIN"] = str(toolchain)
                    except (OSError, subprocess.SubprocessError):
                        pass
                self.command([sys.executable, gate], gate_env)
        if task is None:
            print("Local checks passed for all accepted slices.")
        else:
            print(f"Local checks passed for {task['id']}; not yet accepted.")

    def accept(self, task, note):
        if task is None or task != self.current() or not note.strip():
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
    task = migration.current()
    if args.action == "check":
        migration.check(task)
        return
    migration.inventory()
    if task is None:
        print("All slices are accepted. See migration/progress.json.")
        return
    if args.action == "next":
        print(migration.prompt(task))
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
