"""REL-21: inventory evidence pointers, never run gates or authorize cutover."""

import argparse
import ast
from collections import Counter
from fnmatch import fnmatchcase
import json
import os
from pathlib import Path
import re
import subprocess

ROOT = Path(__file__).resolve().parents[1]
PIN = "87d4578afce2723267de4599b8df178185e200c8"

# These require independent, revision-bound evidence outside the three ledgers.
MISSING = {
    "assertions": "Review pinned scripts, Zig units, docs and persisted Session/config/record fixtures; reconcile every divergence.",
    "execution": "Candidate gate and suite logs with failures, retries and actual skips reconciled to reviewed exclusions.",
    "linux": "Native Linux full suite, isolation, cancellation, Lite PTY and x86_64/aarch64 musl artifact smoke.",
    "macos": "Native macOS full suite, PTY, isolation, desktop auth and arm64 artifact smoke.",
    "windows": "Native Windows preview CLI, jobs, ConPTY/clipboard and install/update in both PowerShell editions.",
    "delivery": "Dependency audit, CI failure blocking, release artifact digests, install/update rollback and live replacement logs.",
    "benchmarks": "Matched full agents, same host/features/profiles/fixtures; verify equivalent Turns and retain raw build, disk, size, PSS/RSS, latency, scheduler, TLS and Lite samples.",
    "REL-17": "Verified WSS memory, continuation and reconnect trials.",
    "REL-18": "Matched tokenizer, prompt and tool schema measurements.",
    "REL-19": "Recorder on/off paired host workloads and sidecar equality.",
    "REL-20": "Disk-backed hot/cold read trials with residency proof.",
    "decision": "Separate maintainer cutover decision and publication authorization.",
}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def relative(name):
    require(isinstance(name, str) and not any(c in name for c in "\\:\0")
            and all(p not in ("", ".", "..") for p in name.split("/")), "unsafe relative path")
    return name


def local(root, name):
    path = root
    for part in relative(name).split("/"):
        path /= part
        require(not path.is_symlink(), f"symlink in evidence path: {name}")
    return path


def unique(pairs):
    obj = {}
    for key, value in pairs:
        require(key not in obj, f"duplicate JSON key: {key}")
        obj[key] = value
    return obj


def pinned_files(reference):
    # Never fetch missing objects, consult a moving checkout or honor Git overrides.
    env = {k: v for k, v in os.environ.items() if k.upper() in ("PATH", "SYSTEMROOT", "WINDIR")}
    env.update(GIT_NO_LAZY_FETCH="1", GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull,
               GIT_NO_REPLACE_OBJECTS="1", GIT_TERMINAL_PROMPT="0")
    if not (reference / ".git").exists():
        raise FileNotFoundError("no reference checkout")
    result = subprocess.check_output(
        ["git", "-C", str(reference), "ls-tree", "-rz", "--name-only", PIN],
        env=env, stderr=subprocess.DEVNULL)
    return set(result.decode().split("\0")) - {""}


def assignments(plan, files, issues):
    tasks = plan["tasks"]
    groups = {
        "source": [(t["id"], t["source"]) for t in tasks],
        "tests": [(t["id"], t["reference_tests"]) for t in tasks],
        "artifacts": [(a["owner"], a["patterns"]) for a in plan["artifacts"]],
    }
    paths = {kind: {} for kind in groups}
    if files is not None:
        for path in sorted(files):
            if path.startswith(("src/", "third_party/")) or path in ("build.zig", "build.zig.zon"):
                kind = "source"
            elif fnmatchcase(path, "tests/test_*.py"):
                kind = "tests"
            elif path.startswith(("scripts/", ".github/", "tests/")) or path in ("install.sh", "install.ps1"):
                kind = "artifacts"
            else:
                continue
            paths[kind][path] = []
    for kind, entries in groups.items():
        for owner, patterns in entries:
            require(owner in {t["id"] for t in tasks}, f"unknown {kind} owner: {owner}")
            require(isinstance(patterns, list), f"invalid {kind} patterns")
            for pattern in patterns:
                relative(pattern)
                if files is None:
                    continue
                matches = [p for p in paths[kind] if (
                    Path(p).name == pattern if kind == "tests" else fnmatchcase(p, pattern))]
                if not matches:
                    issues.append(f"stale {kind}: {owner}: {pattern}")
                for path in matches:
                    owners = paths[kind][path]
                    if owner not in owners:
                        owners.append(owner)
        for path, owners in paths[kind].items():
            if len(owners) != 1:
                issues.append(f"{kind} assignment: {path}: {owners or 'unassigned'}")
    return paths


def inspect_tests(root, names):
    definitions, skips = {}, []
    for name in sorted(names):
        path = local(root, name)
        if not path.is_file():
            continue
        text = path.read_text(encoding="utf-8")
        if name.endswith(".py"):
            skip_pattern = r"\b(skipUnless|skipIf|skipTest|SkipTest|skip)\b\s*\("
            definitions[name] = {node.name for node in ast.walk(ast.parse(text, filename=name))
                                 if isinstance(node, (ast.ClassDef, ast.FunctionDef, ast.AsyncFunctionDef))}
        else:
            skip_pattern = r"#\[ignore\b"
            definitions[name] = set(re.findall(r"(?m)^\s*(?:pub\s+)?(?:async\s+)?fn\s+(\w+)", text))
        for line, source in enumerate(text.splitlines(), 1):
            if re.search(skip_pattern, source):
                skips.append(f"{name}:{line}: {source.strip()}")
    return definitions, skips


def inventory(root, files):
    def load(name):
        path = local(root, f"migration/{name}.json")
        return json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=unique)

    plan, ledger, progress = map(load, ("plan", "cases", "progress"))
    require(plan["baseline"]["commit"] == ledger["baseline"] == progress["baseline"] == PIN,
            "baseline mismatch")
    tasks, cases, accepted = plan["tasks"], ledger["cases"], progress["accepted"]
    require(isinstance(tasks, list) and tasks and isinstance(cases, list) and cases
            and isinstance(accepted, dict), "invalid tasks, cases or accepted ledger")
    ids = [t["id"] for t in tasks]
    require(len(set(ids)) == len(ids) and all(isinstance(i, str) and i.strip() for i in ids),
            "invalid or duplicate task")
    require(list(accepted) == ids[:len(accepted)], "acceptances not ordered prefix")
    issues = []
    if not files:
        files = None
        issues.append("pinned tree unavailable; assignments and case references unverified")
    paths = assignments(plan, files, issues)
    slices, gates = [], set()
    for task in tasks:
        key, gate = task["id"], relative(task["gate"])
        require(gate.startswith("tests/") and gate.endswith(".py") and gate not in gates,
                f"invalid or duplicate gate: {gate}")
        gates.add(gate)
        present = local(root, gate).is_file()
        if not present:
            issues.append(f"missing gate: {key}: {gate}")
        if key not in accepted:
            issues.append(f"not accepted: {key}")
        elif not all(isinstance(accepted[key].get(k), str) and accepted[key][k].strip()
                     for k in ("review", "accepted_at")):
            issues.append(f"incomplete acceptance record: {key}")
        slices.append(dict(task, gate_present=present, acceptance=accepted.get(key)))

    names = gates.copy()
    parity = local(root, "tests/parity")
    names.update(p.relative_to(root).as_posix() for p in parity.glob("test_*.py"))
    seen = set()
    for case in cases:
        key, owner, due = case["id"], case["owner"], case["due"]
        require(isinstance(key, str) and key.strip() and key not in seen, "invalid or duplicate case")
        seen.add(key)
        require(owner in ids and due in ids and ids.index(owner) <= ids.index(due),
                f"invalid owner/due: {key}")
        if "disposition" in case:
            require(isinstance(case["disposition"], str) and case["disposition"].strip(),
                    f"invalid disposition: {key}")
        ref = relative(case["reference"])
        if files is not None and ref not in files:
            issues.append(f"missing pinned reference: {key}: {ref}")
        require(isinstance(case["tests"], list), f"invalid tests: {key}")
        for link in case["tests"]:
            name = relative(link["path"])
            require(name.startswith(("src/", "tests/")) and name.endswith((".rs", ".py"))
                    and isinstance(link["symbol"], str) and link["symbol"].strip(),
                    f"invalid test link: {key}")
            names.add(name)

    definitions, skips = inspect_tests(root, names)
    unresolved = {}
    for case in cases:
        reasons = [] if case["tests"] else ["no tests"]
        for link in case["tests"]:
            name, symbol = link["path"], link["symbol"]
            if name not in definitions:
                reasons.append(f"missing file: {name}")
            elif symbol not in definitions[name]:
                reasons.append(f"definition not located: {name}:{symbol}")
        if reasons:
            unresolved[case["id"]] = reasons
    references = Counter(c["reference"] for c in cases)
    for path in paths["tests"]:
        if not references[path]:
            issues.append(f"no direct case reference: {path}")
    for task in slices:
        due = [c["id"] for c in cases if c["due"] == task["id"]]
        task.update(due=len(due), unresolved=sum(key in unresolved for key in due))
    return dict(ready=False, status="NOT READY", baseline=plan["baseline"], issues=issues,
                assignments=paths if files is not None else None, artifacts=plan["artifacts"],
                slices=slices, cases=cases, unresolved=unresolved, skip_sites=skips,
                dispositions=dict(Counter(c["disposition"] for c in cases if "disposition" in c)),
                missing_proof=MISSING, execution="not assessed; actual skips and failures unknown")


def render(report):
    yield f"REL-21: {report['status']} — {PIN}"
    yield "Static pointers only; no parity inference. Execution: " + report["execution"]
    if report["assignments"] is not None:
        for kind, rows in report["assignments"].items():
            yield f"Pinned {kind}: {len(rows)}"
    yield (f"Cases: {len(report['cases'])}; unresolved: {len(report['unresolved'])}; "
           f"dispositions: {report['dispositions']}; possible skip sites: {len(report['skip_sites'])}")
    for task in report["slices"]:
        state = "recorded" if task["acceptance"] is not None else "pending"
        gate = "present" if task["gate_present"] else "missing"
        yield (f"{task['id']}: acceptance {state}; {task['gate']} {gate}; "
               f"{task['due']} due, {task['unresolved']} unresolved")
    for issue in report["issues"]:
        yield "Review: " + issue
    for case in report["cases"]:
        reasons = report["unresolved"].get(case["id"], [])
        if "disposition" in case:
            reasons = reasons + [case["disposition"]]
        if reasons:
            yield f"{case['id']} ({case['owner']} -> {case['due']}): " + "; ".join(reasons)
    for site in report["skip_sites"]:
        yield "Possible skip: " + site
    for key, proof in report["missing_proof"].items():
        yield f"Missing proof [{key}]: {proof}"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=ROOT)
    parser.add_argument("--reference", type=Path, help="local pinned Zig repository (default: sibling nib-code)")
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()
    root = args.root.resolve()
    try:
        files = pinned_files(args.reference or root.parent / "nib-code")
    except (OSError, subprocess.CalledProcessError):
        files = None
    try:
        report = inventory(root, files)
        output = json.dumps(report, indent=2) if args.json else "\n".join(render(report))
    except (OSError, ValueError, KeyError, TypeError, AttributeError, SyntaxError) as error:
        message = f"invalid evidence: {error}"
        print(json.dumps(dict(ready=False, status="NOT READY", error=message))
              if args.json else "REL-21: NOT READY — " + message)
        return 2
    print(output)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
