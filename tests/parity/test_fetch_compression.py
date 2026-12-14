"""Real ask -> Run -> same-origin fetch, with two isolated loopback servers."""
import gzip
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import sys
import threading
import unittest
import zlib

sys.path.insert(0, str(Path(__file__).resolve().parent))
import test_extensions
import test_loop


class FetchCompression(unittest.TestCase):
    tearDown = test_loop.LoopTest.tearDown
    invoke = test_loop.LoopTest.invoke
    run_js = test_extensions.SessionFetch.run_js

    def setUp(self):
        test_loop.LoopTest.setUp(self)
        self.pages = {}
        self.gets = []
        test = self

        class Pages(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                test.gets.append((self.path, self.headers))
                if self.path == "/start":
                    self.send_response(302)
                    self.send_header("Location", "/gzip")
                    self.send_header("Set-Cookie", "fixture=synthetic")
                    self.end_headers()
                    return
                encoding, media, body = test.pages[self.path]
                self.send_response(200)
                self.send_header("Content-Encoding", encoding)
                self.send_header("Content-Type", media)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        pages = ThreadingHTTPServer(("127.0.0.1", 0), Pages)
        thread = threading.Thread(target=pages.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(pages.server_close)
        self.addCleanup(pages.shutdown)
        self.origin = f"http://127.0.0.1:{pages.server_port}"
        self.env.update(NIB_FETCH_ORIGIN=self.origin, NIB_PROVIDER="chat_completions",
                        CODEX_HOME=str(self.tmp / "codex"))

    def test_negotiate_each_hop_and_render_decoded_text(self):
        html = "<h1>中文</h1>"
        self.pages = {
            "/gzip": ("GZip", "text/html", gzip.compress(html.encode())),
            "/deflate": ("deflate", "text/html", zlib.compress(html.encode())),
            "/plain": ("identity", "text/plain", b"plain"),
            "/utf8": ("gzip", "text/plain", gzip.compress(b"x" * (2**20 - 1) + "中文".encode())),
        }
        _, result = self.run_js(f"""
            const origin = {json.dumps(self.origin)};
            const page = await tools.fetch({{url: origin + "/start"}});
            const raw = await tools.fetch({{url: origin + "/deflate", raw: true}});
            const plain = await tools.fetch({{url: origin + "/plain"}});
            const long = await tools.fetch({{url: origin + "/utf8"}});
            [page, raw.text, plain.text, long.truncated, long.text.length]
        """)
        page = dict(url=self.origin + "/gzip", status=200, content_type="text/html",
                    truncated=False, text="# 中文")
        self.assertEqual(result, [page, html, "plain", True, 2**20 - 1])
        self.assertEqual([path for path, _ in self.gets], ["/start", *self.pages])
        for _, headers in self.gets:
            self.assertEqual(headers.get_all("Accept-Encoding"), ["gzip, deflate"])
            self.assertNotIn("Authorization", headers)
            self.assertNotIn("Cookie", headers)

    def test_bad_streams_and_decoded_limits_reject_in_run(self):
        self.pages = {
            "/unsupported": ("br", "text/plain", b"not identity"),
            "/gzip": ("gzip", "text/plain", gzip.compress(b"text")[:-1]),
            "/deflate": ("deflate", "text/plain", zlib.compress(b"text")[:-1]),
            "/large": ("gzip", "text/plain", gzip.compress(b"x" * (5 * 2**20 + 1))),
            "/json": ("deflate", "application/problem+json", zlib.compress(b'"' + b"x" * 2**20 + b'"')),
            "/binary": ("gzip", "text/plain", gzip.compress(b"bad\xff")),
        }
        urls = [self.origin + path for path in self.pages]
        _, errors = self.run_js(f"""
            const errors = [];
            for (const url of {json.dumps(urls)}) {{
                try {{ await tools.fetch({{url}}); errors.push(null); }}
                catch (e) {{ errors.push(e.message); }}
            }}
            errors
        """)
        self.assertEqual(errors, [
            "fetch: unsupported content encoding",
            "fetch: invalid gzip response",
            "fetch: invalid deflate response",
            "fetch: response exceeds 5 MB",
            "fetch: JSON response text truncated at 1 MiB; request a smaller page or paginate",
            "fetch: binary content (text/plain); download it with bash if needed",
        ])


if __name__ == "__main__":
    unittest.main()
