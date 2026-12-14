#!/usr/bin/env python3
"""Offline Rust CLI diagnostic: one multi-Turn stdin Session, then ask --resume.

Run python3 scripts/bench_session.py --binary target/debug/nib --smoke.
Not a TLS, TUI, process-tree or release comparison. Token counts are scripted
accounting probes, not estimates of the actual prompt footprint.
"""
import argparse
import hashlib
from http.server import BaseHTTPRequestHandler
import json
import os
from pathlib import Path
import platform
import re
import socketserver
import statistics
import subprocess
import sys
import tempfile
import threading
import time


RSS_SCALE = {"darwin": 1, "linux": 1024}.get(sys.platform) if hasattr(os, "wait4") else None
TIMEOUT = 60
MAX_BYTES = 4 << 20


def check(condition, label):
    if not condition:
        raise ValueError(label)


def prompt(i):
    return f"Read proof-{i} and acknowledge Turn {i}."


def proof(i):
    return f"fixture-{i}:" + "0123456789abcdef" * 128


def code(i):
    return f"console.log((await tools.read({{path:'proof-{i}'}})).text)"


def messages(i):
    call = dict(id=f"read-{i}", type="function",
                function=dict(name="run", arguments=json.dumps(dict(code=code(i)))))
    return [dict(role="user", content=prompt(i)),
            dict(role="assistant", tool_calls=[call]),
            dict(role="tool", tool_call_id=call["id"], content=proof(i)),
            dict(role="assistant", content=f"verified-{i}")]


def usage(index):
    return dict(prompt_tokens=1000 + index * 500, completion_tokens=7 + index % 2,
                prompt_cache_hit_tokens=0)


def total(indices):
    return dict(prompt_cache_write_tokens=0,
                **{k: sum(usage(j)[k] for j in indices) for k in usage(0)})


def reply(index):
    turn, phase = divmod(index, 2)
    message = messages(turn)[1 + phase * 2]
    choice = dict(message=message, finish_reason="stop" if phase else "tool_calls")
    return dict(choices=[choice], usage=usage(index))


class Model(BaseHTTPRequestHandler):
    timeout = 5

    def log_message(self, *args):
        pass

    def do_POST(self):
        server = self.server
        index = len(server.requests)
        size = int(self.headers.get("Content-Length", 0))
        if (self.path != "/v1/chat/completions" or
                self.headers.get("Authorization") != "Bearer fixture" or
                not 0 < size <= MAX_BYTES or index >= server.limit):
            server.failed = True
            self.send_error(400)
            return
        server.requests.append(json.loads(self.rfile.read(size)))
        data = json.dumps(reply(index)).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


class Loopback(socketserver.TCPServer):
    # TCPServer avoids HTTPServer's reverse hostname lookup.
    def handle_error(self, request, client_address):
        self.failed = True


def invoke(binary, args, env, cwd, text=""):
    # Files avoid pipe backpressure and let wait4 reap this exact PID instead
    # of using the cumulative high-water mark of all previous children.
    with (tempfile.TemporaryFile(dir=cwd.parent) as stdin,
          tempfile.TemporaryFile(dir=cwd.parent) as stdout,
          tempfile.TemporaryFile(dir=cwd.parent) as stderr):
        stdin.write(text.encode())
        stdin.seek(0)
        rss = None
        start = time.perf_counter_ns()
        with subprocess.Popen([binary, *args], cwd=cwd, env=env, stdin=stdin,
                              stdout=stdout, stderr=stderr) as child:
            try:
                if RSS_SCALE:
                    while True:
                        pid, status, resources = os.wait4(child.pid, os.WNOHANG)
                        if pid:
                            child.returncode = os.waitstatus_to_exitcode(status)
                            rss = resources.ru_maxrss * RSS_SCALE
                            check(rss > 0, "missing peak RSS")
                            break
                        if time.perf_counter_ns() - start > TIMEOUT * 10**9:
                            raise subprocess.TimeoutExpired(child.args, TIMEOUT)
                        time.sleep(0.001)
                else:
                    child.wait(timeout=TIMEOUT)
            except BaseException:
                child.kill()
                raise
            elapsed = (time.perf_counter_ns() - start) / 1e6
        stdout.seek(0)
        stderr.seek(0)
        out, err = [f.read(MAX_BYTES + 1) for f in (stdout, stderr)]
        check(child.returncode == 0, f"CLI exit {child.returncode}: {err[-512:]!r} {out[-512:]!r}")
        check(max(len(out), len(err)) <= MAX_BYTES, "excess CLI output")
        return dict(wall_ms=elapsed, peak_rss_bytes=rss), out.decode(), err.decode()


def validate_log(data, requests, turns):
    check(data.endswith(b"\n"), "unterminated log")
    header, *records = map(json.loads, data.splitlines())
    steps = []
    for row in records:
        if "source" in row:
            # Source snapshots are auxiliary records, not additional Steps.
            check(not row["messages"] and "usage" not in row and
                  row["source"]["code"] == code(len(steps) // 2) and
                  row["source"]["failed"] is False, "unexpected source record")
        else:
            steps.append(row)
    check(len(requests) == len(steps) == 2 * turns, "request or Step count")
    history = header["messages"]
    check(len(history) == 1 and history[0]["role"] == "system" and history[0]["content"],
          "missing system prompt")
    for j, (request, row) in enumerate(zip(requests, steps)):
        i, phase = divmod(j, 2)
        label = f"Turn {i}, Step {phase + 1}"
        expected = messages(i)
        check(request["model"] == row["model"] == "mock" and
              request["tools"][0]["function"]["name"] == "run" and
              request["messages"] == history + ([] if phase else expected[:1]),
              f"{label}: wire history or model")
        check(row["from"] == len(history) and row["turn_step"] == phase + 1
              and row["attempts"] == 1 and not row["repair"], f"{label}: log sequence")
        check(row["usage"] == usage(j), f"{label}: usage")
        logged = row["messages"]
        if phase:
            check(not row["run_results"] and not row["calls"], f"{label}: unexpected Run")
        else:
            run, = row["run_results"]
            call, = row["calls"]
            tool = logged[-1]
            check(run["ok"] is True and tool.pop("run_ok") is True and
                  run["tool_call_id"] == expected[2]["tool_call_id"] and
                  tool.pop("tool_summary") == run["tool_summary"] and
                  run["tool_summary"]["counts"] == [dict(name="read", count=1)] and
                  call["ok"] is True and call["dispatched"] is True and
                  call["name"] == "read" and call["path"] == f"proof-{i}",
                  f"{label}: failed or wrong host read")
        check(logged == (expected[3:] if phase else expected[:3]), f"{label}: logged messages")
        history.extend(logged)
    return total(range(len(steps)))


def validate_resume(out, sid, i):
    events = list(map(json.loads, out.splitlines()))
    names = [name for event in events for name in event]
    check(len(names) == len(events) and names == [
        "start", "usage", "step", "run_start", "run_end", "usage", "step",
        "delta", "usage", "end"], "resume event sequence")
    check(events[0]["start"]["session_id"] == sid and
          [e["step"]["n"] for e in events if "step" in e] == [1, 2], "resume identity or Steps")
    run = events[4]["run_end"]
    check(events[3]["run_start"] == code(i) and run["ok"] is True and
          run["output"] == proof(i), "resume Run")
    end = events[-1]["end"]
    check(end["steps"] == 2 and events[7]["delta"]["text"] == end["text"] == f"verified-{i}",
          "resume answer")
    totals = [total(range(2 * i, 2 * i + n)) for n in range(3)]
    check([e["usage"] for e in events if "usage" in e] == totals and
          end["usage"] == totals[-1], "resume usage")
    return end["usage"]


def trial(binary, turns):
    with (tempfile.TemporaryDirectory(prefix="nib-session-") as root,
          Loopback(("127.0.0.1", 0), Model) as server):
        home = Path(root).resolve()
        cwd = home / "work"
        cwd.mkdir()
        for i in range(turns + 1):
            (cwd / f"proof-{i}").write_text(proof(i), encoding="ascii")
        env = dict(HOME=str(home), USERPROFILE=str(home), TMPDIR=str(home),
                   CODEX_HOME=str(home / "codex"), NIB_HOME=str(home / "nib"),
                   NIB_PROVIDER="chat_completions", NIB_MODEL="mock", NIB_API_KEY="fixture",
                   NIB_BASE_URL=f"http://127.0.0.1:{server.server_address[1]}/v1",
                   NO_PROXY="127.0.0.1", NIB_RECORD="off")
        server.requests = []
        server.failed = False
        server.limit = 2 * turns
        thread = threading.Thread(target=server.serve_forever, args=(0.01,))
        thread.start()
        try:
            text = "".join(prompt(i) + "\n" for i in range(turns)) + "/quit\n"
            session, out, err = invoke(binary, [], env, cwd, text)
            check(out == "".join(f"verified-{i}\n" for i in range(turns)) and
                  err == "".join(f"Run\n{proof(i)}\n" for i in range(turns)),
                  f"stdin transcript mismatch: {err[-256:]!r}")
            directory = home / "nib/sessions"
            path, = directory.glob("*.jsonl")
            sid = path.stem
            check(re.fullmatch("[0-9a-f]{32}", sid), "invalid Session ID")
            before = path.read_bytes()
            session["usage"] = validate_log(before, server.requests, turns)
            server.limit += 2
            resume, out, err = invoke(binary, ["ask", "--json", "--resume", sid, prompt(turns)],
                                      env, cwd)
        finally:
            server.shutdown()
            thread.join()
        check(not server.failed and not err, "loopback failure or resume stderr")
        resume["usage"] = validate_resume(out, sid, turns)
        after = path.read_bytes()
        check(list(directory.glob("*.jsonl")) == [path] and after.startswith(before),
              "resume did not append to original Session")
        usage_all = validate_log(after, server.requests, turns + 1)
        return dict(session=session, resume=resume, session_id=sid, requests=len(server.requests),
                    reads=turns + 1, log_bytes_before=len(before), log_bytes_after=len(after),
                    usage=usage_all)


def artifact(binary):
    digest = hashlib.sha256()
    with binary.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b""):
            digest.update(chunk)
    return dict(path=str(binary), bytes=binary.stat().st_size, sha256=digest.hexdigest())


def measure(binary, smoke):
    binary = binary.resolve(strict=True)
    identity = artifact(binary)
    turns, count = (2, 1) if smoke else (32, 5)
    trials = [trial(binary, turns) for _ in range(count)]
    check(artifact(binary) == identity, "binary changed during measurement")
    medians = {}
    for phase in ("session", "resume"):
        medians[phase] = {key: statistics.median(t[phase][key] for t in trials)
                          for key in ("wall_ms", "peak_rss_bytes") if trials[0][phase][key] is not None}
    return dict(artifact=identity, os=sys.platform, architecture=platform.machine(), smoke=smoke,
                session_turns=turns, resume_turns=1, trials=trials, medians=medians,
                workload="Rust stdin then ask --json --resume; loopback HTTP; synthetic usage",
                wall="spawn through reap including fixture round trips; no warmup"
                     + ("; wait4 polls 1 ms" if RSS_SCALE else ""),
                rss="per CLI wait4 ru_maxrss in bytes, not tree/PSS" if RSS_SCALE else "unavailable")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--smoke", action="store_true")
    args = parser.parse_args()
    print(json.dumps(measure(args.binary, args.smoke), indent=2))


if __name__ == "__main__":
    main()
