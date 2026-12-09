"""Linux read benchmark: python3 scripts/bench_read.py BEFORE AFTER RESULTS.json.

Run with two equivalent Release binaries and GNU time. The temporary fixture
lives under target on a disk-backed filesystem. --smoke validates the hot
fixture once per configuration without claiming matched performance.
"""
import argparse
import contextlib
import ctypes
import json
import mmap
import os
from pathlib import Path
import random
import re
import statistics
import subprocess
import sys
import tempfile
import threading
import time

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class MockHandler(BaseHTTPRequestHandler):
    def log_message(self,*args):
        pass

    def do_POST(self):
        body=json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        messages=body["messages"]
        prompt=next(m["content"] for m in reversed(messages) if m["role"]=="user")
        if any(m["role"]=="tool" for m in messages):
            delta={"content":"done"}
            reason="stop"
        else:
            delta={"tool_calls":[{"index":0,"id":"read_fixture","type":"function","function":{"name":"run","arguments":json.dumps({"code":prompt})}}]}
            reason="tool_calls"
        reply={"choices":[{"index":0,"delta":delta,"finish_reason":reason}],"usage":{"prompt_tokens":100,"completion_tokens":20}}
        data=("data: "+json.dumps(reply)+"\n\ndata: [DONE]\n\n").encode()
        self.send_response(200)
        self.send_header("Content-Type","text/event-stream")
        self.send_header("Content-Length",str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def measure(before, after, output_path, smoke=False):
    if sys.platform != "linux":
        raise SystemExit("This benchmark requires Linux mincore and GNU time")
    libc = ctypes.CDLL(None, use_errno=True)
    with contextlib.ExitStack() as cleanup:
        server = cleanup.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), MockHandler))
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        cleanup.callback(thread.join)
        cleanup.callback(server.shutdown)
        temp = cleanup.enter_context(tempfile.TemporaryDirectory(
            prefix="nib-read-bench-", dir=Path("target").resolve()))
        root = Path(temp)
        target = root / "large.txt"
        line = b"x" * 63 + b"\n"
        target.write_bytes(line * (15 * 1024 * 1024 // 64))
        fd = os.open(target, os.O_RDWR)
        cleanup.callback(os.close, fd)
        os.fsync(fd)
        # The benchmark-only mapping queries residency without touching file pages.
        mapping = cleanup.enter_context(mmap.mmap(fd, 0, access=mmap.ACCESS_COPY))
        address = ctypes.addressof(ctypes.c_char.from_buffer(mapping))
        pages = (len(mapping) + mmap.PAGESIZE - 1) // mmap.PAGESIZE

        def resident():
            vector = (ctypes.c_ubyte * pages)()
            if libc.mincore(ctypes.c_void_p(address), ctypes.c_size_t(len(mapping)), vector):
                raise OSError(ctypes.get_errno())
            return sum(value & 1 for value in vector)

        env = {k:v for k,v in os.environ.items() if k in ("PATH","LANG","LC_ALL","SYSTEMROOT","TERM")}
        env.update(HOME=temp, USERPROFILE=temp, NIB_HOME=str(root / "home"),
                   CODEX_HOME=str(root/"codex"), NO_PROXY="127.0.0.1,localhost",
                   NIB_PROVIDER="chat_completions", NIB_API_KEY="synthetic", NIB_MODEL="mock",
                   NIB_BASE_URL=f"http://127.0.0.1:{server.server_port}")
        # Warm executable/library pages and lock directories outside the samples.
        for binary in (before, after):
            warmup = subprocess.run(
                [binary, "ask", "--json", "await tools.read({path:'large.txt',limit:4})"],
                cwd=temp, env=env, capture_output=True, text=True)
            if warmup.returncode:
                raise RuntimeError(warmup.stdout + warmup.stderr)
        caches=("hot",) if smoke else ("hot","cold")
        tasks = [(cache,offset,label,binary) for cache in caches for offset in (1,245753)
                 for label,binary in (("before",before),("after",after)) for _ in range(1 if smoke else 20)]
        random.Random(42).shuffle(tasks)
        results = []
        for cache, offset, label, binary in tasks:
            if cache == "hot":
                os.pread(fd, len(mapping), 0)
            else:
                os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
            initial_pages = resident()
            if initial_pages != (pages if cache == "hot" else 0):
                raise RuntimeError(f"{cache}: unexpected residency {initial_pages}/{pages}")
            args = json.dumps(dict(path="large.txt", offset=offset, limit=4))
            code = ("const start = Date.now(); const p = await tools.read(" + args + ");"
                    "if (p.text.length !== 256 || p.next_offset !== " + str(offset + 4) + ")"
                    " throw new Error('bad page');"
                    "console.log('READ_MS=' + (Date.now() - start));")
            metrics = root / "time.txt"
            start = time.perf_counter_ns()
            process = subprocess.run(
                ["/usr/bin/time", "-f", "%M %I", "-o", str(metrics),
                 binary, "ask", "--json", code],
                cwd=temp, env=env, capture_output=True, text=True)
            elapsed_ms = (time.perf_counter_ns() - start) / 1e6
            if process.returncode:
                raise RuntimeError(process.stdout + process.stderr)
            events = [json.loads(line) for line in process.stdout.splitlines()]
            runs = [event["run_end"] for event in events if "run_end" in event]
            if len(runs) != 1 or not runs[0]["ok"]:
                raise RuntimeError(process.stdout)
            read_ms = int(re.search(r"READ_MS=(\d+)", runs[0]["output"])[1])
            rss, inputs = map(int, metrics.read_text().split())
            results.append(dict(
                cache=cache, offset=offset, binary=label,
                ms=elapsed_ms, read_ms=read_ms, rss_kib=rss, input_blocks=inputs,
                resident_before=initial_pages, resident_after=resident()))
        output = dict(file_bytes=len(mapping), page_bytes=mmap.PAGESIZE,
                      pages=pages, samples=results)
        Path(output_path).write_text(json.dumps(output, indent=2) + "\n")
        for cache in caches:
            for offset in (1, 245753):
                for binary in ("before", "after"):
                    rows = [r for r in results if (r["cache"], r["offset"], r["binary"])
                            == (cache, offset, binary)]
                    medians = {key: round(statistics.median(r[key] for r in rows), 3)
                               for key in ("ms", "read_ms", "rss_kib",
                                           "input_blocks", "resident_after")}
                    print(cache, offset, binary, medians)


if __name__ == "__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before",type=Path)
    parser.add_argument("after",type=Path)
    parser.add_argument("output",type=Path)
    parser.add_argument("--smoke",action="store_true")
    args=parser.parse_args()
    Path("target").mkdir(exist_ok=True)
    measure(str(args.before.resolve(strict=True)),str(args.after.resolve(strict=True)),args.output,args.smoke)
