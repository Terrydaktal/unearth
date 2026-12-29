"""Indexed-only contracts: private binary records and revoked daemon coverage."""
from __future__ import annotations

import os
import sqlite3
import socket
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

try:
    from .harness import BINARIES, Fixture, run_tool
except ImportError:
    from harness import BINARIES, Fixture, run_tool


class IndexedQueryContractTests(unittest.TestCase):
    def test_dirty_watcher_during_socket_handshake_falls_back_to_live_tree(self):
        binary = BINARIES["unearth"]()
        with tempfile.TemporaryDirectory(prefix="fsx-query-route-") as directory:
            base = Path(directory)
            root = base / "root"
            root.mkdir()
            cache = base / "cache"
            env = {"PATH": os.defpath, "HOME": directory, "XDG_CACHE_HOME": str(cache),
                   "XDG_CONFIG_HOME": str(base / "config"), "XDG_STATE_HOME": str(base / "state")}
            old = root / "match-old"
            old.touch()
            subprocess.run([binary, "--index-refresh", root], env=env, capture_output=True,
                           check=True, timeout=15)
            new = root / "match-new"
            old.rename(new)
            index = cache / "fsx/index"
            database = index / "fsx.db"
            with sqlite3.connect(database) as db:
                db.execute("INSERT OR REPLACE INTO watch_state(root, backend, status, dirty, online, watcher_pid, owner_boot_id, owner_starttime, heartbeat) VALUES(?, 'fixture', 'running', 0, 1, ?, ?, ?, ?)",
                           (str(root), os.getpid(), Path("/proc/sys/kernel/random/boot_id").read_text().strip(),
                            Path("/proc/self/stat").read_text().rsplit(") ", 1)[1].split()[19], int(time.time())))
            args = [binary, "--index-if-watched", "--color=never", "match", root]
            # A covered root and no socket takes the local indexed fallback.
            indexed = subprocess.run(args, env=env, capture_output=True, text=True, check=True, timeout=10)
            self.assertEqual(indexed.stdout.splitlines(), [str(old)])
            with socket.socket(socket.AF_UNIX) as listener:
                listener.bind(str(index / "fsxd.sock"))
                listener.listen(1)
                listener.settimeout(5)
                with subprocess.Popen(args, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as proc:
                    try:
                        peer, _ = listener.accept()
                        with peer:
                            # Handshake proves the process already saw clean coverage.
                            # Revoke it before closing without a usable response.
                            peer.settimeout(5)
                            self.assertTrue(peer.recv(4096))
                            with sqlite3.connect(database) as db:
                                db.execute("UPDATE watch_state SET dirty=1 WHERE root=?", (str(root),))
                        stdout, stderr = proc.communicate(timeout=10)
                    finally:
                        if proc.poll() is None:
                            proc.kill()
                            proc.wait()
            self.assertEqual(proc.returncode, 0, stderr)
            self.assertEqual(stdout.splitlines(), [str(new)])
            self.assertEqual(stderr, "")

    def test_index_binary_records_are_length_framed_and_round_trip_paths(self) -> None:
        with Fixture() as fixture, tempfile.TemporaryDirectory(prefix="fsx-unearth-index-") as cache:
            fixture.populate()
            env = {"XDG_CACHE_HOME": cache}
            result = run_tool(
                "unearth",
                ["--index-refresh", str(fixture.src)],
                env=env,
                timeout=30,
            )
            self.assertEqual(result.returncode, 0, result.plain)
            binary = run_tool(
                "unearth",
                ["--index", "--index-binary", "a.txt", str(fixture.src)],
                env=env,
            )
            self.assertEqual(binary.returncode, 0, binary.plain)
            raw = binary.stdout.encode()
            expected = os.fsencode(fixture.src / "a.txt")
            self.assertEqual(raw, len(expected).to_bytes(4, "little") + expected)
