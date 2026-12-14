#!/usr/bin/env python3
"""Measure the actual fixed prompt/tool payload using isolated loopback requests.

--fixtures emits JSONL without a tokenizer. Counting uses o200k_base
(tiktoken is a measurement-only dependency, not part of nib's runtime).
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


def fixtures(binary):
    observed = []

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            observed.append(body)
            if self.path.endswith("/chat/completions"):
                events = [{"choices": [{"delta": {"content": "ok"}}]}, "[DONE]"]
            elif self.path.endswith("/messages"):
                events = [{"type": "message_start", "message": {}},
                          {"type": "content_block_start", "index": 0,
                           "content_block": {"type": "text", "text": "ok"}},
                          {"type": "content_block_stop", "index": 0},
                          {"type": "message_delta", "delta": {"stop_reason": "end_turn"}},
                          {"type": "message_stop"}]
            else:
                events = [{"type": "response.output_text.delta", "delta": "ok"},
                          {"type": "response.completed", "response": {"status": "completed"}}]
            payload = "".join("data: " + (event if isinstance(event, str) else json.dumps(event)) + "\n\n" for event in events).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

    with tempfile.TemporaryDirectory(prefix="nib-prompt-footprint-") as temporary, ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": .02}, daemon=True)
        thread.start()
        try:
            root = Path(temporary).resolve()
            home, cwd, codex = root / "nib", root / "work", root / "codex"
            for path in (home, cwd, codex):
                path.mkdir()
            base = f"http://127.0.0.1:{server.server_port}"
            (codex / "auth.json").write_text(json.dumps({"tokens": {"access_token": "synthetic", "account_id": "synthetic"}}))
            env = {key: os.environ[key] for key in ("PATH", "SYSTEMROOT", "WINDIR", "LANG", "LC_ALL") if key in os.environ}
            env.update(HOME=temporary, USERPROFILE=temporary, NIB_HOME=str(home), CODEX_HOME=str(codex),
                       NIB_BASE_URL=base, NIB_CONTEXT_WINDOW="128000", NIB_CODEX_TRANSPORT="sse",
                       NIB_API_KEY="synthetic", DEEPSEEK_API_KEY="synthetic", ANTHROPIC_API_KEY="synthetic",
                       NIB_AUTH_ISSUER=base, NO_PROXY="127.0.0.1")
            cases = [("chat_completions", "mock", True), ("codex", "gpt-6.2-sol", False),
                     ("anthropic", "claude-sonnet-5-5", False), ("deepseek", "deepseek-flash", False),
                     ("custom", "gemini-3-flash", False), ("custom", "unknown-model", False)]
            for provider, model, common in cases:
                run_env = dict(env, NIB_PROVIDER=provider, NIB_MODEL=model)
                if common:
                    run_env.update(NIB_TUNE="validation=none", NIB_PATCHES_OFF="all")
                if provider == "custom":
                    run_env["NIB_PROVIDER"] = "fixture"
                    (home / "config.toml").write_text(f'[providers.fixture]\nprotocol="chat_completions"\nbase_url="{base}"\nmodel="{model}"\ncontext_window=128000\n')
                else:
                    (home / "config.toml").unlink(missing_ok=True)
                result = subprocess.run([str(binary), "ask", "--json", "--effort", "default", "Hello"],
                                        cwd=cwd, env=run_env, capture_output=True, text=True, timeout=15)
                if result.returncode != 0:
                    raise RuntimeError("Synthetic prompt request failed")
                body = observed[-1]
                if "instructions" in body:
                    system = next((m["content"] for m in body["input"] if m.get("role") == "developer"), body["instructions"])
                elif "system" in body:
                    system = "\n".join(block["text"] for block in body["system"])
                else:
                    system = body["messages"][0]["content"]
                system = system.replace(str(cwd), "/work")
                if common:
                    yield {"system": system.split("\n\nInstructions below apply in order;")[0]}
                else:
                    start = json.loads(result.stdout.splitlines()[0])["start"]
                    header = json.loads((home / "sessions" / (start["session_id"] + ".jsonl")).read_text().splitlines()[0])
                    yield dict(provider=provider, model=model, family=header["family"], profile=header["profile"],
                               system=system, tools=body["tools"])
        finally:
            server.shutdown()
            thread.join()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path(__file__).resolve().parents[1] / "target/release/nib")
    parser.add_argument("--fixtures", action="store_true")
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()
    rows = list(fixtures(args.binary.resolve()))
    if args.fixtures:
        for row in rows:
            print(json.dumps(row, ensure_ascii=False))
        return
    try:
        import tiktoken
    except ImportError:
        raise SystemExit("tiktoken is required for token counts; use --fixtures for the raw payload")
    encoding = tiktoken.get_encoding("o200k_base")
    for row in rows:
        system = len(encoding.encode_ordinary(row.pop("system")))
        tools = row.pop("tools", None)
        count = len(encoding.encode_ordinary(json.dumps(tools, ensure_ascii=False, separators=(",", ":")))) if tools is not None else None
        row.update(system_tokens=system, tool_definition_tokens=count, fixed_tokens=system + count if count is not None else None)
    if args.json:
        print(json.dumps(rows, indent=2))
    else:
        for row in rows:
            if row["fixed_tokens"] is None:
                print(f'Common: {row["system_tokens"]:,} tokens')
            else:
                print(f'{row["provider"]}/{row["model"]} ({row["family"]} → {row["profile"]}): {row["system_tokens"]:,} system + {row["tool_definition_tokens"]:,} tools = {row["fixed_tokens"]:,} tokens')


if __name__ == "__main__":
    main()
