"""Isolated client/daemon contracts. Build --features watcher --bins first."""
import contextlib
import os
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import time
import unittest

BIN = Path(os.environ.get("UNEARTH_BIN_DIR", Path(__file__).resolve().parents[1] / "target/release"))


class Watch(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.base = Path(temp.name)
        self.root = self.base / "test"
        self.root.mkdir()
        self.db = self.base / "db"
        self.env = {**os.environ, "XDG_CACHE_HOME": str(self.base / "cache"),
                    "XDG_STATE_HOME": str(self.base / "state"),
                    "XDG_CONFIG_HOME": str(self.base / "config"),
                    "XDG_RUNTIME_DIR": str(self.base), "FSX_INDEX_DB": str(self.db)}
        self.proc = None
        self.addCleanup(self.stop)

    def stop(self):
        if self.proc is not None:
            proc, self.proc = self.proc, None
            proc.terminate()
            try:
                proc.wait(timeout=8)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
                self.fail("daemon did not exit on SIGTERM")

    def query(self, sql, *args):
        if not self.db.is_file():
            return []
        with contextlib.closing(sqlite3.connect(f"file:{self.db}?mode=ro", uri=True, timeout=1)) as conn:
            return conn.execute(sql, args).fetchall()

    def until(self, predicate, message):
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                self.fail("fsxd exited prematurely")
            try:
                if predicate():
                    return
            except sqlite3.OperationalError as error:
                if "no such table" not in str(error) and "locked" not in str(error):
                    raise
            time.sleep(0.025)
        self.fail(message)

    def start(self):
        self.proc = subprocess.Popen([BIN/"fsxd", self.root], env=self.env, stdout=subprocess.DEVNULL)
        self.until(lambda: self.query("SELECT status, online, dirty FROM watch_state") == [("running", 1, 0)], "not ready")

    def search(self, *args, live=False):
        mode = "--live" if live else "--index-if-watched"
        out = subprocess.run([BIN/"unearth",mode, "-H", *args,self.root],
                             env=self.env,capture_output=True,timeout=8)
        self.assertEqual(out.returncode, 0, out.stderr)
        return sorted(out.stdout.splitlines())

    def entries(self, name):
        return self.query("SELECT e.size,e.link_count FROM entries e JOIN strings s ON s.id=e.name_id WHERE s.value=?", name)

    def test_search_parity(self):
        sub = self.root / "foo"
        sub.mkdir()
        for name in ["within", "foo.txt", "name%_hi", "100%", "abÉé", "ÉCOLE", "é",
                     "Kelvin", "ſign", "digit4", r"literal\d", "__LITERAL_STAR__", "a*b", "A", os.fsdecode(b"raw_\xff"), "raw_%FF", "a\ntab"]:
            (sub/name).touch()
        (self.root/"FooBar").mkdir()
        (self.root/".ignore").write_text("within\n")
        external = self.base/"external"
        external.mkdir()
        (external/"outside").touch()
        (self.root/"link").symlink_to(external)
        self.start()
        for prefix in [[],["-F"]]:
            for terms in [["foo"], ["*"], ["%_"], ["é"], ["É"], ["/"], ["*/"], ["/fo*/"],
                          ["foo/"], ["foo*"], ["k*"], ["sign"], ["*ign"], ["K*"], ["__LITERAL_STAR__"], [r"\d"], [r"a\*b"],
                          ["-r","^within$"], ["-r","^foo$"], ["-r","within$"], ["-r","/foo/within$"], ["-r","25"], ["-r",r"\d"], ["--ignore","*"], ["-R","*"],
                          ["--follow-links","*"], ["--lossless-paths", "raw_"], ["--lossless-paths", "%FF"],
                          ["--sort","name","desc","--limit","3","*"], ["--counts","*"]]:
                with self.subTest(prefix=prefix, terms=terms):
                    args = prefix + terms
                    self.assertEqual(self.search(*args), self.search(*args,live=True))
        for opts in [["-F", "foo", "within"], ["-F", "--contains-all", "foo"],
                     ["-F", "--contains-all", "*foo*"], ["-F", "--contains-all", "foo", "w*"]]:
            with self.subTest(opts=opts):
                self.assertEqual(self.search(*opts), self.search(*opts, live=True))
        self.assertEqual(len(self.search(r"\d")),1)
        self.assertEqual(self.search("%_"),[os.fsencode(sub/"name%_hi")])

    def test_resume_legacy_name_collection(self):
        (self.root / "keep").touch()
        self.start()
        self.stop()
        with contextlib.closing(sqlite3.connect(self.db)) as conn:
            conn.execute("DELETE FROM index_meta WHERE key LIKE 'watch_names_%'")
            conn.execute("INSERT INTO strings(value) VALUES ('legacy-orphan')")
            conn.commit()
        self.start()
        self.until(lambda: not self.query("SELECT id FROM strings WHERE value='legacy-orphan'"), "legacy name not reclaimed")
        self.assertEqual(self.search("keep"), [os.fsencode(self.root / "keep")])

    def test_live_replacement_keeps_the_new_owner(self):
        self.start()
        previous = self.proc
        self.proc = subprocess.Popen([BIN/"fsxd", self.root], env=self.env, stdout=subprocess.DEVNULL)
        try:
            self.assertEqual(previous.wait(timeout=12), 0)
            self.until(lambda: self.query("SELECT watcher_pid,status,dirty FROM watch_state") ==
                       [(self.proc.pid, "running", 0)], "replacement never claimed its root")
            (self.root / "after-restart").touch()
            self.until(lambda: self.entries("after-restart"), "replacement not indexing")
        finally:
            if previous.poll() is None:
                previous.terminate()
                previous.wait(timeout=8)

    def test_restart(self):
        self.start()
        old = self.root / "born"
        old.touch()
        self.until(lambda: self.entries("born"),"create not indexed")
        self.stop()
        old.rename(self.base / "away")
        self.start()
        self.assertEqual(self.entries("born"), [])
        self.assertEqual(self.search("born"), [])

    def test_hardlinks(self):
        a, b = self.root/"first", self.root/"second"
        a.write_bytes(b"a"*1024)
        self.start()
        os.link(a, b)
        self.until(lambda: self.entries("first")==self.entries("second")==[(1024,2)], "new alias")
        a.write_bytes(b"b"*4096)
        self.until(lambda: self.entries("second")==[(4096,2)], "write via other alias")
        b.rename(self.base/"moved")
        self.until(lambda: not self.entries("second"), "move out")
        (self.base/"moved").unlink()
        a.touch()
        self.until(lambda: self.entries("first")==[(4096,1)], "old alias")

    def test_unwatched_alias(self):
        folder = self.root / "sub"
        folder.mkdir()
        item, outside = folder / "data%", self.base / "elsewhere"
        item.write_bytes(b"a" * 1024)
        os.link(item, outside)
        self.start()
        self.assertEqual(self.query("SELECT link_count FROM watch_alias_probes"), [(2,)])
        outside.write_bytes(b"b" * 131072)
        self.check_size_parity()

        inside = folder / "second"
        outside.rename(inside)
        self.until(lambda: self.entries("second") and not self.query(
            "SELECT 1 FROM watch_alias_probes"), "closed alias group")
        inside.rename(outside)
        self.until(lambda: self.query("SELECT link_count FROM watch_alias_probes") == [(2,)],
                   "moved-out alias no longer tracked")

    def test_guard_budget_does_not_limit_directory_coverage(self):
        try:
            watches = int(Path("/proc/sys/fs/inotify/max_user_watches").read_text())
        except OSError:
            watches = 8192
        budget = min(watches // 64, 8192)
        for i in range(budget + 8):
            (self.root / f"item{i}").touch()
        self.start()
        inotify = self.query("SELECT backend FROM watch_state") == [("inotify",)]

        def check_watch_count(directories):
            if not inotify:
                return
            count = 0
            for descriptor in Path(f"/proc/{self.proc.pid}/fdinfo").iterdir():
                try:
                    count += descriptor.read_text().count("inotify wd:")
                except FileNotFoundError:
                    continue  # a short-lived descriptor closed during enumeration
            self.assertGreaterEqual(count, directories)
            self.assertLessEqual(count, directories + budget)

        check_watch_count(1)
        build = self.root / "target" / "debug"
        build.mkdir(parents=True)
        self.until(lambda: self.entries("debug"), "new directory not covered")
        (build / "linked-output").write_bytes(b"result")
        self.until(lambda: self.entries("linked-output") == [(6, 1)], "build output missed")
        self.assertEqual(self.search("linked-output"), self.search("linked-output", live=True))
        check_watch_count(3)

    def test_link_created_outside_after_startup(self):
        original = self.root / "before"
        original.mkdir()
        (original / "first").write_bytes(b"a" * 1024)
        self.start()
        current = self.root / "after"
        original.rename(current)
        self.until(lambda: self.entries("after"), "parent move not indexed")
        (current / "late").write_bytes(b"b" * 1024)
        self.until(lambda: self.entries("late") == [(1024, 1)], "new file not indexed")
        for name in ("first", "late"):
            outside = self.base / name
            os.link(current / name, outside)
            self.until(lambda: self.entries(name) == [(1024, 2)], f"missed external link to {name}")
            outside.write_bytes(b"c" * 262144)
            self.check_size_parity()

    def check_size_parity(self):
        for opts in [["--sizes", "*"], ["--long", "*"], ["--sort", "size", "desc", "*"]]:
            self.assertEqual(self.search(*opts), self.search(*opts, live=True))
        listings = os.environ.get("FSX_LISTINGS_DIR")
        for tool, args in [("tree", ["-aS", "-L", "2"]), ("twig", ["-laS"])]:
            explicit = os.environ.get(f"FSX_{tool.upper()}_BIN")
            if explicit or listings:
                program = Path(explicit) if explicit else Path(listings) / tool / "target/release" / tool
                for flag in [[], ["-H"]]:
                    def output(db):
                        return subprocess.check_output([program, *args, *flag, self.root],
                            env={**self.env, "FSX_INDEX_DB": str(db)}, timeout=5)
                    with self.subTest(tool=tool, flag=flag):
                        self.assertEqual(output(self.db), output(self.base / "absent"))

    def test_move_out_replacement(self):
        item, folder = self.root / "same", self.root / "sub"
        item.touch()
        folder.mkdir()
        (folder/"lost").touch()
        self.start()
        item.rename(self.base / "out")
        folder.rename(self.base / "outside")
        item.write_bytes(b"new")
        folder.mkdir()
        (folder/"early").touch()
        self.until(lambda: self.entries("early"), "reused folder")
        # Move cookies expire after two seconds; require coverage beyond expiry.
        time.sleep(2.45)
        (folder/"late").touch()
        self.until(lambda: self.entries("late"), "lost watch on replacement")
        self.assertEqual(self.entries("same"),[(3,1)])
        self.assertEqual(self.entries("lost"),[])
        self.assertEqual(self.search("*"),self.search("*",live=True))

    def test_overlap(self):
        sibling = self.base / "test-"
        sibling.mkdir()
        child = self.root / "child"
        child.mkdir()
        result = subprocess.run([BIN/"fsxd",self.root,sibling,child],env=self.env,
                                capture_output=True,timeout=4)
        self.assertNotEqual(result.returncode,0)
        self.assertIn(b"overlap",result.stderr)

    def test_parent_and_garbage(self):
        folder = self.root/"sub"
        folder.mkdir()
        os.utime(folder,(1500000000,1500000000))
        self.start()
        for i in range(320):
            (folder/f"old{i}").write_bytes(b"new")
        self.until(lambda: self.entries("old319"), "not indexed")
        indexed = self.query("SELECT e.mtime FROM entries e JOIN strings s ON s.id=e.name_id WHERE s.value='sub'")
        self.assertGreater(indexed[0][0], 1500000000)
        for i in range(320):
            (folder/f"old{i}").rename(folder/f"new{i}")
        self.until(lambda: self.entries("new319"),"rename")
        self.until(lambda: not self.query("SELECT id FROM strings WHERE value GLOB 'old*'"), "orphan names")
        self.assertEqual(self.search("new"), self.search("new",live=True))


if __name__ == "__main__":
    unittest.main()
