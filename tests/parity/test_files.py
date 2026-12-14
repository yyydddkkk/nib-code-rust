"""Offline file service parity cases via the Rust library integration driver.

The driver supplies Run/Turn boundaries only. It does not simulate JS, Session
logs, TUI or child delivery. Those assertions need their owning slices.
"""
import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import threading
import unittest

ROOT = Path(__file__).resolve().parents[2]
DRIVER = Path(os.environ.get("NIB_FILE_TEST_BIN", ROOT / "target/debug/examples/file_workflows"))
sys.path.insert(0,str(ROOT/"tests"))
import test_loop


class Driver:
    def __init__(self, root, state, denied=()):
        self.process = subprocess.Popen(
            [str(DRIVER), str(root), str(state), *map(str, denied)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
        )

    def request(self, op, **args):
        self.process.stdin.write(json.dumps(dict(op=op, **args)) + "\n")
        self.process.stdin.flush()
        return json.loads(self.process.stdout.readline())

    def call(self, op, **args):
        result = self.request(op, **args)
        assert "ok" in result, result
        return result["ok"]

    def close(self):
        self.process.stdin.close()
        self.process.wait(timeout=10)
        self.process.stdout.close()
        assert self.process.returncode == 0


class FileTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="nib-files-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve() / "workspace"
        self.root.mkdir()
        self.state = self.root.parent / "state"
        self.driver = self.start()

    def start(self):
        driver = Driver(self.root, self.state, ["private"])
        self.addCleanup(driver.close)
        return driver

    def test_pagination_and_tail(self):
        content = "one\r\n" + "蓝" * 7000 + "\n\nlast"
        p = self.root / "text"
        p.write_bytes(content.encode())
        parts = []
        offset = 1
        while offset is not None:
            page = self.driver.call("read", path="text", offset=offset, limit=1)
            parts.append(page["text"])
            offset = page["next_offset"]
        self.assertEqual("".join(parts), content)
        self.assertEqual(self.driver.call("read", path="text", tail=2),
                         {"text": "\nlast", "next_offset": None})
        self.assertEqual(self.driver.call("read", path="text", limit=0),
                         {"text": "", "next_offset": 1})
        self.assertEqual(self.driver.call("read", path="text", offset=20),
                         {"text": "", "next_offset": None})
        self.assertIn("tail cannot be combined", self.driver.request(
            "read", path="text", tail=1, offset=1)["error"])
        p.write_bytes(b"")
        self.assertEqual(self.driver.call("read", path="text", tail=1),
                         {"text": "", "next_offset": None})

    def test_size_boundary(self):
        p = self.root / "large"
        with p.open("wb") as f:
            f.write(b"first\n")
            f.truncate(16 * 1024 * 1024 + 1)
        self.assertEqual(self.driver.call("read", path="large", limit=1),
                         {"text": "first\n", "next_offset": 2})
        with p.open("ab") as f:
            f.write(b"x")
        self.assertIn("StreamTooLong", self.driver.request("read", path="large", limit=1)["error"])

    def test_write_warns_once_after_an_incomplete_read(self):
        p = self.root / "long.txt"
        p.write_text("first\n" + "other\n" * 2000)
        page = self.driver.call("read", path="long.txt")
        self.assertEqual(page["next_offset"], 2001)
        self.assertEqual(len(page["text"].split("\n")), 2001)
        result = self.driver.call("write", path="./long.txt", content="replacement\n")
        self.assertEqual(result["bytes"], 12)
        self.assertIn("not fully read", result["warning"])
        self.assertEqual(self.driver.call("write", path="long.txt", content="another replacement\n"), {"bytes": 20})
        self.assertEqual(p.read_bytes(), b"another replacement\n")

    def test_write_only_warns_for_incomplete_coverage_in_its_own_run(self):
        p = self.root / "long.txt"
        original = "first\n" + "other\n" * 2000
        p.write_text(original)
        tail = self.driver.call("read", path="long.txt", offset=2001)
        head = self.driver.call("read", path="long.txt")
        self.driver.call("read", path="long.txt", limit=1)
        self.assertNotIn("warning", self.driver.call("write", path="long.txt",
                         content=head["text"] + tail["text"] + "end\n"))
        self.assertEqual(p.read_text(), original + "end\n")
        self.driver.call("read", path="long.txt", offset=2001)
        self.assertEqual(self.driver.call("edit", path="long.txt", old_text="first", new_text="edited"),
                         {"replaced": 1})
        self.driver.call("read", path="long.txt")
        self.driver.call("run")
        self.assertNotIn("warning", self.driver.call("write", path="long.txt", content="deliberate"))
        self.assertEqual(p.read_text(), "deliberate")

    def test_coverage_does_not_merge_across_file_versions(self):
        target=self.root/"long.txt"
        target.write_text("old\n"*2001)
        self.driver.call("read",path="long.txt",offset=2001)
        target.write_text("new\n"*2001)
        self.driver.call("read",path="long.txt")
        result=self.driver.call("write",path="long.txt",content="replacement")
        self.assertIn("not fully read",result["warning"])

    def test_tail_only_read_records_incomplete_coverage(self):
        target=self.root/"tail.txt";target.write_text("one\ntwo\nlast")
        self.assertEqual(self.driver.call("read",path="tail.txt",tail=2),{"text":"two\nlast","next_offset":None})
        result=self.driver.call("write",path="tail.txt",content="replacement")
        self.assertIn("not fully read",result["warning"])

    def test_stale_write_and_observation_survives_run_boundaries(self):
        p = self.root / "observed"
        p.write_text("before\n")
        self.driver.call("read", path="observed")
        self.driver.call("run")
        timestamp = p.stat()
        p.write_text("others\n")
        os.utime(p, ns=(timestamp.st_atime_ns, timestamp.st_mtime_ns + 1000000000))
        self.assertIn("changed since", self.driver.request("write", path="observed", content="stale")["error"])
        self.assertEqual(self.driver.call("read", path="./observed")["text"], "others\n")
        self.start().call("write", path="observed", content="child\n")
        self.assertIn("changed since", self.driver.request("write", path="observed", content="stale")["error"])
        self.driver.call("read", path="observed")
        self.driver.call("write", path="observed", content="fresh")
        self.assertEqual(p.read_text(), "fresh")

    @unittest.skipUnless(os.name == "posix", "POSIX permissions and links")
    def test_unseen_write_permissions_symlinks_and_hardlinks(self):
        p = self.root / "target"
        p.write_text("original\n")
        p.chmod(0o751)
        inode = p.stat().st_ino
        os.link(p, self.root / "hardlink")
        (self.root / "symlink").symlink_to("target")
        self.driver.call("write", path="symlink", content="replacement\n")
        self.driver.call("edit", path="symlink", old_text="replacement", new_text="edited")
        self.driver.call("write", path="nested/new", content="created\n")
        self.assertEqual(p.read_text(), "edited\n")
        self.assertEqual(stat.S_IMODE(p.stat().st_mode), 0o751)
        self.assertNotEqual(p.stat().st_ino, inode)
        self.assertEqual((self.root / "hardlink").read_text(), "original\n")
        self.assertEqual((self.root / "hardlink").stat().st_ino, inode)
        self.assertTrue((self.root / "symlink").is_symlink())
        self.assertEqual((self.root / "nested/new").read_text(), "created\n")
        self.assertFalse(list(self.root.rglob(".nib-*")))

    @unittest.skipUnless(os.name=="posix","POSIX symlink semantics")
    def test_atomic_replace_resolves_dangling_links_and_refuses_invalid_parents(self):
        (self.root/"dangling").symlink_to("nested/new")
        self.driver.call("write",path="dangling",content="created")
        self.assertTrue((self.root/"dangling").is_symlink())
        self.assertEqual((self.root/"nested/new").read_text(),"created")
        (self.root/"absolute").symlink_to(self.root/"nested/new")
        self.driver.call("write",path="absolute",content="updated")
        self.assertEqual((self.root/"nested/new").read_text(),"updated")
        (self.root/"loop").symlink_to("loop")
        self.assertIn("error",self.driver.request("write",path="loop",content="no"))
        self.assertIn("error",self.driver.request("write",path="nested/new/child",content="no"))
        self.assertTrue((self.root/"loop").is_symlink())
        self.assertFalse(list(self.root.rglob(".nib-*")))

    @unittest.skipUnless(os.name == "posix", "POSIX symlinks and lock names")
    def test_cross_process_edits_coordinate_aliases_and_symlinks(self):
        (self.root / "sub").mkdir()
        (self.root / "link").symlink_to("shared")
        (self.root / "directory-link").symlink_to("sub", target_is_directory=True)
        paths = ["shared", "./sub/../shared", "link", "directory-link/../shared"]
        markers = [f"<worker-{i}>" for i in range(4)]
        original = "\n".join(markers * 2) + "\n"
        target = self.root / "shared"
        target.write_text(original)
        barrier = threading.Barrier(4)
        errors = []
        def work(driver, i):
            try:
                barrier.wait(timeout=5)
                for j in range(150):
                    result = driver.call("edit", path=paths[i], old_text=markers[i],
                                         new_text=markers[i] + f"[addition-{i}-{j}]", all=True)
                    assert result == {"replaced": 2}, result
            except Exception as e:
                errors.append(e)
        threads = [threading.Thread(target=work, args=(self.start(), i)) for i in range(4)]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join(timeout=30)
            self.assertFalse(thread.is_alive())
        self.assertFalse(errors, errors)
        expected = original
        for i, marker in enumerate(markers):
            for j in range(150):
                addition = f"[addition-{i}-{j}]"
                self.assertEqual(target.read_text().count(addition), 2)
                expected = expected.replace(marker, marker + addition)
        self.assertEqual(target.read_text(), expected)
        self.assertTrue((self.root / "link").is_symlink())
        self.assertEqual([p.name for p in (self.state / "locks").iterdir()],
                         [hashlib.sha256(os.fsencode(target)).hexdigest()])
        self.assertFalse(list(self.root.glob(".nib-*")))

    def test_atomic_replace_never_exposes_partial_bytes(self):
        p = self.root / "atomic"
        a, b = "a" * 98304, "b" * 131072
        p.write_text(a)
        observations, failures = set(), []
        stop = threading.Event()
        def reader():
            while not stop.is_set():
                data = p.read_bytes()
                if data not in {a.encode(), b.encode()}:
                    failures.append(len(data))
                    return
                observations.add(len(data))
        thread = threading.Thread(target=reader)
        thread.start()
        try:
            for i in range(100):
                self.driver.call("write", path="atomic", content=a if i % 2 else b)
        finally:
            stop.set()
            thread.join(timeout=5)
        self.assertFalse(thread.is_alive())
        self.assertEqual(failures, [])
        self.assertEqual(observations, {len(a), len(b)})
        self.assertFalse(list(self.root.glob(".nib-*")))

    def test_search_and_boundaries(self):
        (self.root / ".gitignore").write_text("*.skip\n!keep.skip\n")
        (self.root / "a.skip").write_text("needle")
        (self.root / "keep.skip").write_text("before\n蓝 needle\nafter\n")
        (self.root / "b.txt").write_text("x" * 600 + "needle" + "蓝" * 200)
        (self.root / "binary.txt").write_bytes(b"\0needle")
        (self.root / "private").write_text("fixture")
        (self.root / "sub").mkdir()
        (self.root / "sub" / "z.txt").write_text("NEEDLE")
        (self.root.parent / "outside").write_text("outside")
        (self.root / "link").symlink_to(self.root.parent / "outside")
        self.assertEqual(self.driver.call("glob", pattern="*.{txt,skip}")["paths"],
                         ["b.txt", "binary.txt", "keep.skip", "sub/z.txt"])
        self.assertEqual(self.driver.call("glob", pattern="**/*.txt", limit=1),
                         {"paths": ["b.txt"], "truncated": True})
        result = self.driver.call("grep", pattern="needle", ignore_case=True, context=1)
        self.assertEqual([m["path"] for m in result["matches"]], ["b.txt", "keep.skip", "sub/z.txt"])
        self.assertEqual(result["matches"][0]["column"], 601)
        self.assertLessEqual(len(result["matches"][0]["text"].encode()), 500)
        self.assertIn("needle", result["matches"][0]["text"])
        self.assertEqual(result["matches"][1]["column"], 5)
        self.assertEqual(result["matches"][1]["before"], ["before"])
        self.assertEqual(result["matches"][1]["after"], ["after"])
        for path in ["../outside", "link", "private", str(self.state)]:
            self.assertIn("error", self.driver.request("read", path=path))
            self.assertIn("error", self.driver.request("write", path=path, content="no"))
        self.driver.call("run", path="sub")
        self.assertEqual(self.driver.call("read", path="z.txt")["text"], "NEEDLE")
        self.assertIn("error", self.driver.request("run", path="../../"))

    def test_grep_json_quoted_invalid_pattern_and_final_utf8_match(self):
        (self.root/"tail.jsonl").write_text("界"*200+"尾")
        match=self.driver.call("grep",pattern="尾")["matches"][0]
        self.assertEqual(match["column"],601)
        self.assertTrue(match["text"].endswith("尾"))
        self.assertLessEqual(len(match["text"].encode()),500)
        pattern='"\n('
        error=self.driver.request("grep",pattern=pattern)["error"]
        self.assertTrue(error.startswith("invalid pattern "+json.dumps(pattern,ensure_ascii=False)+":"))
        pattern="界"*70+"("
        error=self.driver.request("grep",pattern=pattern)["error"]
        preview=pattern.encode()[:200].decode("utf-8","ignore")
        self.assertTrue(error.startswith("invalid pattern "+json.dumps(preview,ensure_ascii=False)+":"))

    def test_exact_edit_and_attribution(self):
        p = self.root / "a"
        p.write_text("first\nold\nlast\n")
        self.driver.call("edit", path="a", old_text="old", new_text="new")
        p.write_text("external\nnew\nlast\n")
        self.driver.call("edit", path="a", old_text="new", new_text="old")
        self.driver.call("write", path="empty", content="")
        self.driver.call("edit", path="a", old_text="old", new_text="old")
        self.assertIn("closest line: L2", self.driver.request(
            "edit", path="a", old_text="old\nmissing", new_text="x")["error"])
        changes = self.driver.call("changes")
        self.assertEqual([(c["path"], c["added"], c["removed"], c["created"]) for c in changes],
                         [("a", 2, 2, False), ("empty", 0, 0, True)])
        self.assertNotIn("+external", changes[0]["diff"])
        self.assertIn("-old\n+new", changes[0]["diff"])
        self.assertEqual(self.driver.call("changes"), [])

    def test_undo_files_and_conflict(self):
        a, binary = self.root / "a", self.root / "二进制"
        a.write_text("old")
        binary.write_bytes(b"\0\xff\x80before")
        self.driver.call("begin")
        self.driver.call("edit", path="a", old_text="old", new_text="first")
        self.driver.call("run")
        self.driver.call("write", path="a", content="last")
        self.driver.call("write", path="新目录/中文.txt", content="created")
        self.driver.call("write", path="二进制", content="replaced")
        self.driver.call("finish")
        self.driver.call("begin")
        self.driver.call("write", path="a", content="second")
        self.driver.call("finish")
        snapshots = list(self.state.rglob("*.before"))
        self.assertEqual(len(snapshots), 3)
        if os.name == "posix":
            self.assertTrue(all(stat.S_IMODE(p.stat().st_mode) == 0o600 for p in snapshots))
        self.assertEqual(self.driver.call("undo")["restored"], [str(a)])
        self.assertEqual(a.read_text(), "last")
        a.write_text("external")
        result = self.driver.call("undo")
        self.assertEqual(result["skipped"], [str(a)])
        self.assertIn("no files changed", result["reason"])
        self.assertEqual(binary.read_text(), "replaced")
        self.assertTrue((self.root / "新目录/中文.txt").exists())
        a.write_text("last")
        result = self.driver.call("undo")
        self.assertEqual(result["deleted"], [str(self.root / "新目录/中文.txt")])
        self.assertEqual(a.read_text(), "old")
        self.assertEqual(binary.read_bytes(), b"\0\xff\x80before")
        self.assertIn("Nothing to undo", self.driver.call("undo")["reason"])
        self.assertFalse(list(self.state.rglob("*.before")))

    def test_undo_large_original_does_not_block_write(self):
        p = self.root / "large"
        with p.open("wb") as f:
            f.truncate(16 * 1024 * 1024 + 2)
        self.driver.call("begin")
        self.assertEqual(self.driver.call("write", path="large", content="small"), {"bytes": 5})
        self.driver.call("finish")
        self.assertIn("undo snapshot could not be read or saved", self.driver.call("undo")["reason"])
        self.assertEqual(p.read_text(), "small")


class SessionFiles(unittest.TestCase):
    setUp=test_loop.LoopTest.setUp
    tearDown=test_loop.LoopTest.tearDown
    invoke=test_loop.LoopTest.invoke

    def ask(self,codes,*args):
        for i,code in enumerate(codes):
            reply=test_loop.run_call(code)
            reply["choices"][0]["message"]["tool_calls"][0]["id"]=f"run-{i}"
            self.replies.append(reply)
        self.replies.append(test_loop.answer("done"))
        result=self.invoke("ask","--json",*args,"File fixture")
        self.assertEqual(result.returncode,0,result.stdout+result.stderr)
        events=[json.loads(line) for line in result.stdout.splitlines()]
        sid=events[0]["start"]["session_id"]
        rows=[json.loads(line) for line in (Path(self.env["NIB_HOME"])/"sessions"/(sid+".jsonl")).read_text().splitlines()]
        runs=[event["run_end"] for event in events if "run_end" in event]
        self.assertEqual(len(runs),len(codes))
        return events,rows,runs

    def test_full_js_read_bytes_and_actual_run_summary(self):
        (self.cwd/"unicode.txt").write_text("蓝"*16000)
        (self.cwd/"ascii.txt").write_text("x"*48000)
        code="""const [a,b]=await Promise.all([tools.read({path:"unicode.txt"}),tools.read({path:"ascii.txt"})]);
if(a.text!=="蓝".repeat(16000)||b.text!=="x".repeat(48000)||a.next_offset!==null||b.next_offset!==null)throw Error("incomplete");
"ok" """
        events,rows,runs=self.ask([code])
        self.assertTrue(runs[0]["ok"],runs)
        self.assertEqual(runs[0]["output"],'result: "ok"')
        summary=runs[0]["tool_summary"]
        self.assertEqual(summary["counts"],[{"name":"read","count":2}])
        self.assertEqual(summary["files"],[{"tool":"read","path":"unicode.txt"},{"tool":"read","path":"ascii.txt"}])
        step=next(row for row in rows if "run_results" in row and row["run_results"])
        self.assertEqual(step["tool_bytes"],96060)
        self.assertEqual(step["output_bytes"],12)
        self.assertEqual([c["result_bytes"] for c in step["calls"]],[48030,48030])
        self.assertEqual(step["messages"][-1]["tool_summary"],summary)
        self.assertEqual(step["messages"][-1]["content"],runs[0]["output"])
        self.assertEqual(events[-1]["end"]["timing"]["tool_bytes"],96060)
        prompt=rows[0]["messages"][0]["content"]
        for name in ("read","write","edit","glob","grep","sleep"):
            self.assertIn("tools."+name,prompt)

    def test_multi_run_accounting_and_summary_overflow(self):
        (self.cwd/"a.txt").write_text("蓝"*16000)
        (self.cwd/"b.txt").write_text("x"*48000)
        codes=['(await tools.read({path:"a.txt"})).text.length',"1","2","3",'(await tools.read({path:"b.txt"})).text.length']
        reply=test_loop.run_call("")
        calls=reply["choices"][0]["message"]["tool_calls"]
        calls[:]=[{"id":f"r{i}","type":"function","function":{"name":"run","arguments":json.dumps({"code":code})}} for i,code in enumerate(codes)]
        self.replies.extend([reply,test_loop.answer("done")])
        process=self.invoke("ask","--json","multiple Runs")
        self.assertEqual(process.returncode,0,process.stderr)
        events=[json.loads(line) for line in process.stdout.splitlines()]
        runs=[e["run_end"] for e in events if "run_end" in e]
        self.assertEqual(len(runs),5)
        sid=events[0]["start"]["session_id"]
        path=Path(self.env["NIB_HOME"])/"sessions"/(sid+".jsonl")
        step=next(row for line in path.read_text().splitlines() if (row:=json.loads(line)).get("run_results"))
        self.assertEqual([r["tool_bytes"] for r in step["run_results"]],[48030,0,0,0,48030])
        self.assertEqual(step["tool_bytes"],96060)
        self.assertEqual(events[-1]["end"]["timing"]["tool_bytes"],96060)
        (self.cwd/"small").write_text("hi")
        _,rows,runs=self.ask(['for(let i=0;i<205;i++) await tools.read({path:"small"}); 205'])
        summary=runs[0]["tool_summary"]
        self.assertEqual(summary["counts"],[{"name":"read","count":200}])
        self.assertEqual(summary["omitted"],5)
        self.assertEqual(summary["files"],[{"tool":"read","path":"small"}])
        self.assertEqual(len(summary["operations"]),200)
        step=next(row for row in rows if row.get("run_results"))
        self.assertEqual(len(step["calls"]),200)
        self.assertEqual(step["calls_omitted"],5)

    def test_run_cwd_scopes_file_paths_and_keeps_changes_relative_to_session(self):
        (self.cwd/"file.txt").write_text("root")
        (self.cwd/"sub").mkdir()
        (self.cwd/"sub/file.txt").write_text("child")
        reply=test_loop.run_call("")
        reply["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]=json.dumps({
            "cwd":"sub","code":'let p=await tools.read({path:"file.txt"}); await tools.write({path:"new.txt",content:p.text});p.text'})
        self.replies.extend([reply,test_loop.answer("done")])
        process=self.invoke("ask","--json","scoped")
        self.assertEqual(process.returncode,0,process.stderr)
        end=next(e["run_end"] for line in process.stdout.splitlines() if "run_end" in (e:=json.loads(line)))
        self.assertEqual(end["output"],'result: "child"')
        self.assertEqual(end["changes"][0]["path"],"sub/new.txt")
        self.assertEqual((self.cwd/"sub/new.txt").read_text(),"child")
        self.assertFalse((self.cwd/"new.txt").exists())
        self.assertIn({"name":"write","detail":"sub/new.txt","failed":False},
                      [{k:o[k] for k in ("name","detail","failed")} for o in end["tool_summary"]["operations"]])

    def test_actual_mutation_changes_summary_and_workspace_limits(self):
        (self.cwd/"same.txt").write_text("same\n")
        code="""await tools.write({path:"notes.txt",content:"a\\nb\\n"});
await tools.edit({path:"notes.txt",old_text:"b",new_text:"B"});
await tools.write({path:"same.txt",content:"same\\n"});"""
        events,rows,runs=self.ask([code])
        self.assertTrue(runs[0]["ok"],runs)
        self.assertEqual((self.cwd/"notes.txt").read_text(),"a\nB\n")
        self.assertEqual(len(runs[0]["changes"]),1)
        change=runs[0]["changes"][0]
        self.assertEqual({k:change[k] for k in ("path","created","added","removed")},
                         {"path":"notes.txt","created":True,"added":3,"removed":1})
        self.assertIn("-b",change["diff"])
        self.assertIn("+B",change["diff"])
        self.assertEqual(runs[0]["tool_summary"]["counts"],[{"name":"write","count":2},{"name":"edit","count":1}])

        outside=self.tmp/"outside.txt";outside.write_text("outside")
        auth=Path(self.env["NIB_HOME"])/"auth.json"
        auth.write_text('{"fixture":"not accessible"}')
        code=f"""const checks=await Promise.all([
tools.read({{path:{json.dumps(str(auth))}}}).then(()=>false,()=>true),
tools.write({{path:{json.dumps(str(outside))},content:"bad"}}).then(()=>false,()=>true),
tools.edit({{path:{json.dumps(str(outside))},old_text:"outside",new_text:"bad"}}).then(()=>false,()=>true)]);
checks.every(Boolean)"""
        _,_,runs=self.ask([code])
        self.assertEqual(runs[0]["output"],"result: true")
        self.assertEqual(outside.read_text(),"outside")
        self.assertEqual(auth.read_text(),'{"fixture":"not accessible"}')

    def test_actual_file_call_record_and_offline_replay(self):
        (self.cwd/"fixture.txt").write_text("first\nsecond")
        self.env["NIB_RECORD"]="on"
        events,rows,runs=self.ask(['(await tools.read({path:"fixture.txt"})).text'])
        self.assertEqual(runs[0]["output"],'result: "first\\nsecond"')
        sid=events[0]["start"]["session_id"]
        path=Path(self.env["NIB_HOME"])/"sessions"/(sid+".calls.jsonl")
        calls=[json.loads(line) for line in path.read_text().splitlines()]
        self.assertEqual(calls[0]["name"],"read")
        self.assertEqual(calls[0]["args"],{"path":"fixture.txt"})
        self.assertEqual(json.loads(calls[0]["result"]),{"text":"first\nsecond","next_offset":None})
        self.assertEqual(calls[0]["sha256"],hashlib.sha256(calls[0]["result"].encode()).hexdigest())
        step=next(r for r in rows if r.get("run_results"))
        self.assertEqual(calls[-1]["meta"]["rust_recording_id"],step["run_results"][0]["rust_recording_id"])
        # Offline replay must return recorded bytes, not read the current file.
        (self.cwd/"fixture.txt").write_text("changed")
        result=self.invoke("replay",sid,"--all","--json")
        self.assertEqual(result.returncode,0,result.stderr)
        self.assertEqual(json.loads(result.stdout)["matched"],1)
        self.assertEqual((self.cwd/"fixture.txt").read_text(),"changed")

    def test_committed_steps_share_recorded_results_but_not_sessions(self):
        source = self.cwd / "shared.txt"
        source.write_text("same result")
        self.env["NIB_RECORD"] = "on"
        code = '(await tools.read({path:"shared.txt"})).text'
        events, _, _ = self.ask([code, "42", code])
        sid = events[0]["start"]["session_id"]
        directory = Path(self.env["NIB_HOME"]) / "sessions"

        def reads(session_id):
            path = directory / (session_id + ".calls.jsonl")
            return [row for row in map(json.loads, path.read_text().splitlines())
                    if row.get("name") == "read"]

        first, second = reads(sid)
        self.assertEqual((first["step"], second["step"]), (1, 3))
        self.assertEqual(json.loads(first["result"])["text"], "same result")
        self.assertEqual(second["result"], {"same_as": first["sha256"]})
        other, _, _ = self.ask([code])
        self.assertEqual(reads(other[0]["start"]["session_id"])[0]["result"], first["result"])
        source.unlink()
        result = self.invoke("replay", sid, "--all", "--json")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout)["matched"], 3)

    def test_resume_restores_only_committed_literal_hashes(self):
        self.env["NIB_RECORD"] = "on"
        source = self.cwd / "shared.txt"
        source.write_text("retained")
        code = '(await tools.read({path:"shared.txt"})).text'
        events, _, _ = self.ask([code])
        sid = events[0]["start"]["session_id"]
        path = Path(self.env["NIB_HOME"]) / "sessions" / (sid + ".calls.jsonl")
        first, meta = map(json.loads, path.read_text().splitlines())
        orphan = first["result"].replace("retained", "orphan")
        with path.open("ab") as f:
            for row in (dict(first, step=3, result=orphan,
                             sha256=hashlib.sha256(orphan.encode()).hexdigest()),
                        dict(meta, step=3)):
                f.write((json.dumps(row) + "\n").encode())
            f.write(b'{"step":')
        self.ask([code], "--resume", sid)
        source.write_text("orphan")
        self.ask([code], "--resume", sid)
        calls = [r for r in map(json.loads, path.read_text().splitlines()) if r.get("name")]
        self.assertEqual([r["step"] for r in calls], [1, 3, 5])
        self.assertEqual(calls[1]["result"], {"same_as": first["sha256"]})
        self.assertEqual(calls[2]["result"], orphan)
        source.unlink()
        replay = self.invoke("replay", sid, "--all", "--json")
        self.assertEqual(replay.returncode, 0, replay.stderr)
        self.assertEqual(json.loads(replay.stdout)["matched"], 3)

    def test_resume_compacts_interleaved_completions_in_physical_order(self):
        self.env["NIB_RECORD"] = "on"
        for name in ("first", "second", "orphan"):
            (self.cwd / name).write_text(name)
        code = '(await tools.read({path:"%s"})).text'
        events, _, _ = self.ask([code % "first", code % "second"])
        sid = events[0]["start"]["session_id"]
        path = Path(self.env["NIB_HOME"]) / "sessions" / (sid + ".calls.jsonl")
        a, am, b, bm = path.read_bytes().splitlines(keepends=True)
        first, second = json.loads(a), json.loads(b)
        orphan = first["result"].replace("first", "orphan")
        future = dict(first, step=4, result=orphan,
                      sha256=hashlib.sha256(orphan.encode()).hexdigest())

        def group(*rows):
            return b"".join((json.dumps(row) + "\n").encode() for row in rows)

        # Step 1 finished last. Neither future footer can confer identity,
        # even with a copied native ID. Preserve the original row bytes.
        late = b"  " + a + am
        path.write_bytes(group(dict(json.loads(bm), step=6)) + b + bm +
                         group(future, dict(json.loads(am), step=4)) + late + b'{"step":')
        self.ask([code % name for name in ("first", "second", "orphan")], "--resume", sid)
        retained = b + bm + late
        data = path.read_bytes()
        self.assertTrue(data.startswith(retained))
        rows = list(map(json.loads, data[len(retained):].splitlines()))
        self.assertEqual([r["step"] for r in rows], [4, 4, 5, 5, 6, 6])
        self.assertEqual([r["result"] for r in rows[::2]],
                         [{"same_as": first["sha256"]}, {"same_as": second["sha256"]}, orphan])
        if os.name == "posix":
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
        for name in ("first", "second", "orphan"):
            (self.cwd / name).unlink()
        replay = self.invoke("replay", sid, "--all", "--json")
        self.assertEqual(replay.returncode, 0, replay.stderr)
        self.assertEqual(json.loads(replay.stdout)["matched"], 5)

    @unittest.skipUnless(os.name == "posix", "POSIX flock and file size limit")
    def test_interleaved_restore_lock_and_partial_write_leave_original_intact(self):
        import fcntl
        self.env["NIB_RECORD"] = "on"
        (self.cwd / "input").write_text("original")
        code = '(await tools.read({path:"input"})).text'
        events, _, _ = self.ask([code])
        sid = events[0]["start"]["session_id"]
        path = Path(self.env["NIB_HOME"]) / "sessions" / (sid + ".calls.jsonl")
        # Pad a retained row beyond the child limit without limiting the main log.
        original = b'{"step":20,"run":0,"meta":{}}\n' + b" " * 524288 + path.read_bytes()
        path.write_bytes(original)
        with path.open("r+") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.ask([code], "--resume", sid)
            self.assertEqual(path.read_bytes(), original)

        self.replies.extend([test_loop.run_call(code), test_loop.answer("done")])
        wrapper = """import os, resource, signal, sys
signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
resource.setrlimit(resource.RLIMIT_FSIZE, (262144, 262144))
os.execv(sys.argv[1], sys.argv[1:])
"""
        result = subprocess.run([sys.executable, "-c", wrapper, str(test_loop.BIN),
                                 "ask", "--json", "--resume", sid, "File fixture"],
                                cwd=self.cwd, env=self.env, capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stderr.count("tool call recording disabled"), 1, result.stderr)
        self.assertEqual(path.read_bytes(), original)
        self.ask([code], "--resume", sid)
        first, _, new, _ = map(json.loads, path.read_bytes().splitlines())
        self.assertEqual(new["result"], {"same_as": first["sha256"]})

    def test_resume_does_not_alias_unverified_results(self):
        self.env["NIB_RECORD"] = "on"
        (self.cwd / "shared.txt").write_text("correct")
        code = '(await tools.read({path:"shared.txt"})).text'
        for fault in ("wrong identity", "changed bytes", "incomplete", "missing footer"):
            with self.subTest(fault=fault):
                events, _, _ = self.ask([code])
                sid = events[0]["start"]["session_id"]
                path = Path(self.env["NIB_HOME"]) / "sessions" / (sid + ".calls.jsonl")
                original, footer = map(json.loads, path.read_text().splitlines())
                expected = original["result"]
                if fault == "wrong identity":
                    footer["meta"]["rust_recording_id"] = "bad"
                elif fault == "changed bytes":
                    original["result"] = "different"
                elif fault == "incomplete":
                    footer["meta"]["incomplete"] = True
                rows = [original] if fault == "missing footer" else [original, footer]
                path.write_text("".join(json.dumps(r) + "\n" for r in rows))
                self.ask([code], "--resume", sid)
                new = list(map(json.loads, path.read_text().splitlines()))[-2]
                self.assertEqual(new["step"], 3)
                self.assertEqual(new["result"], expected)

    def test_recorded_file_output_preserves_payload_budget_and_replays(self):
        (self.cwd/"large.txt").write_text("x"*50000)
        self.env.update(NIB_RECORD="on",NIB_MAX_STEPS="1",NIB_RUN_OUTPUT_BYTES="16384")
        self.replies.append(test_loop.run_call('console.log((await tools.read({path:"large.txt"})).text)'))
        result=self.invoke("ask","--json","file output")
        self.assertNotEqual(result.returncode,0)
        events=[json.loads(line) for line in result.stdout.splitlines()]
        run=next(e["run_end"] for e in events if "run_end" in e)
        preview=run["output"].removesuffix("\n[0 Steps left in this Turn]")
        self.assertGreater(len(preview.encode()),15*1024)
        self.assertLessEqual(len(preview.encode()),16*1024)
        self.assertIn("bytes omitted",preview)
        sid=events[0]["start"]["session_id"]
        main=Path(self.env["NIB_HOME"])/"sessions"/(sid+".jsonl")
        tool=next(m for row in map(json.loads,main.read_text().splitlines()) for m in row["messages"] if m["role"]=="tool")
        self.assertEqual(tool["content"],run["output"])
        replay=self.invoke("replay",sid,"--all","--json")
        self.assertEqual(replay.returncode,0,replay.stderr)
        report=json.loads(replay.stdout)
        self.assertEqual(report["matched"],1,report)
        self.assertEqual(report["reports"][0]["output"],run["output"])

    def test_failed_script_reports_confirmed_changes_not_source_guesses(self):
        code='await tools.write({path:"actual.txt",content:"created"}); throw Error("fixture"); await tools.write({path:"never.txt",content:"never"});'
        _,rows,runs=self.ask([code])
        self.assertFalse(runs[0]["ok"])
        self.assertTrue(runs[0]["output"].startswith('Confirmed file changes (write/edit):\n- created "actual.txt"\n'))
        self.assertNotIn('created "never.txt"',runs[0]["output"])
        self.assertTrue((self.cwd/"actual.txt").is_file())
        self.assertFalse((self.cwd/"never.txt").exists())
        step=next(row for row in rows if row.get("run_results"))
        self.assertEqual(step["run_results"][0]["completion_summary"],'Confirmed file changes (write/edit):\n- created "actual.txt"')

    def test_js_round_trip_and_default_pagination(self):
        original=('蓝"\\\t\r\n' * 4000 + "last").encode()
        (self.cwd/"text.txt").write_bytes(original)
        lines="".join(f"line {i}\r\n" for i in range(4400))+"last"
        (self.cwd/"pages.txt").write_bytes(lines.encode())
        code="""let offset=1,text="",offsets=[];
while(offset!==null){const p=await tools.read({path:"text.txt",offset});text+=p.text;offset=p.next_offset;}
await tools.write({path:"copy.txt",content:text});
offset=1;text="";
while(offset!==null){const p=await tools.read({path:"pages.txt",offset});text+=p.text;offset=p.next_offset;offsets.push(offset);}
await tools.write({path:"pages-copy.txt",content:text});offsets"""
        _,_,runs=self.ask([code])
        self.assertEqual(runs[0]["output"],"result: [2001,4001,null]")
        self.assertEqual((self.cwd/"copy.txt").read_bytes(),original)
        self.assertEqual((self.cwd/"pages-copy.txt").read_bytes(),lines.encode())

    def test_external_change_refuses_stale_write_and_exact_edit_refreshes_observation(self):
        target=self.cwd/"target.txt";target.write_text("before")
        def reply(index,code):
            row=test_loop.run_call(code)
            row["choices"][0]["message"]["tool_calls"][0]["id"]=f"r{index}"
            return row
        other=test_loop.LoopTest()
        other.setUp()
        self.addCleanup(other.doCleanups)
        self.addCleanup(other.tearDown)
        other.cwd=self.cwd
        other.env["NIB_HOME"]=self.env["NIB_HOME"]
        def changed():
            other.replies.extend([test_loop.run_call('await tools.write({path:"target.txt",content:"external"})'),test_loop.answer("done")])
            second=other.invoke("ask","--json","other Session")
            if second.returncode!=0:
                raise RuntimeError(second.stderr)
            return reply(1,'await tools.write({path:"target.txt",content:"unsafe"}).then(()=>false,e=>e.message.includes("changed since"))')
        self.replies.extend([
            reply(0,'await tools.read({path:"target.txt"})'),changed,
            reply(2,'await tools.edit({path:"target.txt",old_text:"external",new_text:"edited"})'),
            reply(3,'await tools.write({path:"target.txt",content:"final"})'),
            test_loop.answer("done")])
        result=self.invoke("ask","--json","file state")
        self.assertEqual(result.returncode,0,result.stderr)
        runs=[e["run_end"] for line in result.stdout.splitlines() if "run_end" in (e:=json.loads(line))]
        self.assertEqual([r["ok"] for r in runs],[True]*4)
        self.assertEqual(runs[1]["output"],"result: true")
        self.assertEqual(runs[1]["changes"],[])
        self.assertEqual(target.read_text(),"final")

    @unittest.skipUnless(os.name=="posix","POSIX symlinks")
    def test_protected_store_and_aliases_are_not_searchable(self):
        state=self.cwd/"nib-state"
        state.mkdir()
        self.env["NIB_HOME"]=str(state)
        (state/"auth.json").write_text('{"fixture":"synthetic-protected"}')
        (self.cwd/"alias.json").symlink_to("nib-state/auth.json")
        (self.cwd/"public.txt").write_text("Alpha\nBETA\n")
        code="""const denied=await Promise.all(["nib-state/auth.json","alias.json"].map(path=>tools.read({path}).then(()=>false,()=>true)));
const g=await tools.glob({pattern:"*"});
const m=await tools.grep({pattern:/alpha/i});
const exact=await tools.grep({pattern:/alpha/i,ignore_case:false});
const hidden=await tools.grep({pattern:"synthetic-protected"});
({denied,paths:g.paths,match:m.matches.map(x=>[x.path,x.line,x.column]),exact:exact.matches.length,hidden:hidden.matches.length})"""
        _,_,runs=self.ask([code])
        self.assertTrue(runs[0]["ok"],runs)
        data=json.loads(runs[0]["output"].removeprefix("result: "))
        self.assertEqual(data["denied"],[True,True])
        self.assertNotIn("nib-state/auth.json",data["paths"])
        self.assertNotIn("alias.json",data["paths"])
        self.assertEqual(data["match"],[["public.txt",1,1]])
        self.assertEqual((data["exact"],data["hidden"]),(0,0))

    def test_compaction_archive_is_readable_without_granting_write_access(self):
        self.env["NIB_CONTEXT_WINDOW"]="16000"
        self.replies.append(test_loop.answer("old"*4500))
        first=self.invoke("ask","--json","first")
        self.assertEqual(first.returncode,0,first.stderr)
        sid=json.loads(first.stdout.splitlines()[0])["start"]["session_id"]
        self.replies.append(test_loop.answer("older"*3000))
        second=self.invoke("ask","--json","--resume",sid,"second")
        self.assertEqual(second.returncode,0,second.stderr)
        original="界"*1600+"ARCHIVED_FIXTURE_MIDDLE"+"尾"*1600
        self.replies.extend([test_loop.run_call("console.log("+json.dumps(original,ensure_ascii=False)+")"),400])
        third=self.invoke("ask","--json","--resume",sid,"third")
        self.assertNotEqual(third.returncode,0)
        path=Path(self.env["NIB_HOME"])/"sessions"/(sid+".outputs")/(hashlib.sha256(original.encode()).hexdigest()[:32]+".txt")
        self.replies.extend([test_loop.answer("handoff"),
                             test_loop.run_call(f'const p=await tools.read({{path:{json.dumps(str(path))}}}); if(!p.text.includes("ARCHIVED_FIXTURE_MIDDLE"))throw Error("missing"); const denied=await tools.write({{path:{json.dumps(str(path))},content:"oops"}}).then(()=>false,()=>true); [p.text.includes("ARCHIVED_FIXTURE_MIDDLE"),denied]'),
                             test_loop.answer("recovered")])
        recovered=self.invoke("--resume",sid,text="/compact\nrecover\n/quit\n")
        self.assertEqual(recovered.returncode,0,recovered.stderr)
        self.assertEqual(path.read_text(),original)
        self.assertIn("[true,true]",recovered.stderr)
        self.assertIn("recovered",recovered.stdout)

    def test_undo_is_turn_scoped_private_and_restores_created_file(self):
        target=self.cwd/"target.txt"
        target.write_text("original")
        self.replies.extend([test_loop.run_call('await tools.edit({path:"target.txt",old_text:"original",new_text:"first"}); await tools.write({path:"new.txt",content:"created"});'),
                             test_loop.answer("done"), test_loop.answer("checked")])
        result=self.invoke(text="modify\n/undo\ncheck\n/quit\n")
        self.assertEqual(result.returncode,0,result.stderr)
        self.assertEqual(target.read_text(),"original")
        self.assertFalse((self.cwd/"new.txt").exists())
        self.assertIn("restored:",result.stderr)
        self.assertIn("deleted:",result.stderr)
        self.assertEqual(len(self.requests),3)
        history=self.requests[-1][2]["messages"]
        self.assertTrue(any(m["content"].startswith("[undo requested]") for m in history if m["role"]=="user"))
        self.assertTrue(any(m["content"].startswith("[undo]") for m in history if m["role"]=="user"))
        self.assertFalse(any("source" in m for m in history))
        path=next((Path(self.env["NIB_HOME"])/"sessions").glob("*.jsonl"))
        messages=[m for line in path.read_text().splitlines() for m in json.loads(line)["messages"] if m.get("source")=="undo"]
        self.assertEqual(len(messages),2)
        self.assertTrue(all(m["role"]=="user" for m in messages))
        self.assertFalse(list(Path(self.env["NIB_HOME"]).rglob("*.before")))

    def test_actual_undo_conflict_is_atomic_and_resume_has_no_old_undo(self):
        target=self.cwd/"target";target.write_text("old")
        self.replies.extend([test_loop.run_call('await tools.write({path:"target",content:"new"});await tools.write({path:"created",content:"created"});'),
                             test_loop.answer("done")])
        process=subprocess.Popen([str(test_loop.BIN)],cwd=self.cwd,env=self.env,stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
        try:
            process.stdin.write("edit\n");process.stdin.flush()
            self.assertEqual(process.stdout.readline().strip(),"done")
            target.write_text("external")
            out,err=process.communicate("/undo\n/quit\n",timeout=10)
            self.assertEqual(process.returncode,0,err+out)
            self.assertIn("Undo refused; no files changed",err)
            self.assertIn("skipped (external change or incomplete snapshot)",err)
            self.assertEqual(target.read_text(),"external")
            self.assertTrue((self.cwd/"created").exists())
        finally:
            if process.poll() is None:process.kill();process.communicate()
        path=next((Path(self.env["NIB_HOME"])/"sessions").glob("*.jsonl"))
        resumed=self.invoke("--resume",path.stem,text="/undo\n/quit\n")
        self.assertEqual(resumed.returncode,0,resumed.stderr)
        self.assertIn("Nothing to undo in this process",resumed.stderr)
        self.assertEqual(target.read_text(),"external")
        self.assertTrue((self.cwd/"created").exists())
        self.replies.extend([test_loop.run_call('await tools.write({path:"target",content:"new after resume"})'),test_loop.answer("done")])
        later=self.invoke("--resume",path.stem,text="new edit\n/undo\n/quit\n")
        self.assertEqual(later.returncode,0,later.stderr)
        self.assertIn("restored:",later.stderr)
        self.assertEqual(target.read_text(),"external")

    @unittest.skipUnless(os.name=="posix","POSIX cancellation")
    def test_canceled_turn_keeps_undo_for_confirmed_edit(self):
        import signal,time
        target=self.cwd/"target.txt"
        target.write_text("before")
        self.replies.append(test_loop.run_call('await tools.write({path:"target.txt",content:"after"}); await tools.sleep(10000);'))
        process=subprocess.Popen([str(test_loop.BIN)],cwd=self.cwd,env=self.env,stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
        try:
            process.stdin.write("modify\n");process.stdin.flush()
            deadline=time.monotonic()+5
            while target.read_text()!="after" and time.monotonic()<deadline:
                time.sleep(.01)
            self.assertEqual(target.read_text(),"after")
            process.send_signal(signal.SIGINT)
            out,err=process.communicate("/undo\n/quit\n",timeout=10)
            self.assertEqual(process.returncode,0,err+out)
            self.assertEqual(target.read_text(),"before")
            self.assertIn("restored:",err)
        finally:
            if process.poll() is None:
                process.kill();process.communicate()

    @unittest.skipUnless(os.name=="posix","POSIX flock and SIGTERM")
    def test_actual_lock_wait_is_interruptible_for_read_edit_write(self):
        import fcntl,signal,time
        target=self.cwd/"locked.txt";target.write_text("before")
        locks=Path(self.env["NIB_HOME"])/"locks";locks.mkdir(parents=True)
        lock_path=locks/hashlib.sha256(os.fsencode(target.resolve())).hexdigest()
        lock_path.touch()
        inode=lock_path.stat().st_ino
        with lock_path.open("r+") as lock:
            fcntl.flock(lock,fcntl.LOCK_EX)
            for code in ('await tools.read({path:"locked.txt"})',
                         'await tools.edit({path:"locked.txt",old_text:"before",new_text:"after"})',
                         'await tools.write({path:"locked.txt",content:"after"})'):
                self.replies.append(test_loop.run_call(code))
                process=subprocess.Popen([str(test_loop.BIN),"ask","--json","locked"],cwd=self.cwd,env=self.env,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
                try:
                    prefix=[]
                    for line in process.stdout:
                        prefix.append(line)
                        if "run_start" in json.loads(line): break
                    self.assertTrue(any("run_start" in json.loads(line) for line in prefix))
                    time.sleep(.12)
                    self.assertIsNone(process.poll())
                    started=time.monotonic()
                    process.send_signal(signal.SIGTERM)
                    remainder,err=process.communicate(timeout=5)
                    self.assertNotEqual(process.returncode,0,err+remainder)
                    self.assertLess(time.monotonic()-started,3)
                    self.assertEqual(target.read_text(),"before")
                    self.assertEqual(lock_path.stat().st_ino,inode)
                finally:
                    if process.poll() is None:process.kill();process.communicate()

    @unittest.skipUnless(os.name=="posix","POSIX flock")
    def test_independent_file_workers_progress_while_another_path_is_locked(self):
        import fcntl,time
        target=self.cwd/"locked.txt";target.write_text("before")
        locks=Path(self.env["NIB_HOME"])/"locks";locks.mkdir(parents=True)
        lock_path=locks/hashlib.sha256(os.fsencode(target.resolve())).hexdigest()
        lock_path.touch()
        self.replies.extend([test_loop.run_call('await Promise.all([tools.write({path:"locked.txt",content:"after"}),tools.write({path:"free.txt",content:"free"})]); "done"'),
                             test_loop.answer("done")])
        with lock_path.open("r+") as lock:
            fcntl.flock(lock,fcntl.LOCK_EX)
            process=subprocess.Popen([str(test_loop.BIN),"ask","--json","independent"],cwd=self.cwd,env=self.env,stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True)
            try:
                deadline=time.monotonic()+5
                while not (self.cwd/"free.txt").exists() and time.monotonic()<deadline:
                    time.sleep(.01)
                self.assertEqual((self.cwd/"free.txt").read_text(),"free")
                self.assertEqual(target.read_text(),"before")
                fcntl.flock(lock,fcntl.LOCK_UN)
                out,err=process.communicate(timeout=10)
                self.assertEqual(process.returncode,0,err+out)
                self.assertEqual(target.read_text(),"after")
            finally:
                if process.poll() is None:process.kill();process.communicate()

    @unittest.skipUnless(sys.platform=="linux" and Path("/usr/bin/time").is_file(),"Linux mincore and GNU time")
    def test_native_read_benchmark_smoke(self):
        output=self.tmp/"read-bench.json"
        result=subprocess.run([sys.executable,str(ROOT/"scripts/bench_read.py"),str(test_loop.BIN),str(test_loop.BIN),str(output),"--smoke"],
                              cwd=ROOT,env=self.env,capture_output=True,text=True,timeout=30)
        self.assertEqual(result.returncode,0,result.stderr)
        data=json.loads(output.read_text())
        self.assertEqual(data["file_bytes"],15*1024*1024)
        self.assertEqual(len(data["samples"]),4)
        self.assertEqual({(row["binary"],row["offset"]) for row in data["samples"]},
                         {(label,offset) for label in ("before","after") for offset in (1,245753)})
        self.assertTrue(all(row["resident_before"]==data["pages"] and row["rss_kib"]>0 for row in data["samples"]))


if __name__ == "__main__":
    unittest.main()
