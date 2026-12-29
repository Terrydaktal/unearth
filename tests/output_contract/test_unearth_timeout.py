"""Unearth deadline/cancellation contracts on the real, uninstrumented binary.

UNEARTH-NO-DEFAULT-DEADLINE: a slow consumer must not truncate a complete search.
UNEARTH-EXPLICIT-DEADLINE: requested zero/finite deadlines still report expiry.
UNEARTH-CTRL-C: terminal cancellation remains prompt without a search deadline.

The bounded stdout pipe supplies the delay; no production hooks, daemon, slow
user disk, privilege escalation, or injected shared library is required.
"""

from __future__ import annotations

import fcntl
import os
import pty
import select
import signal
import subprocess
import tempfile
import termios
import time
import unittest
from pathlib import Path

try:
    from .harness import BINARIES
except ImportError:  # unittest discover -s tests/output_contract
    from harness import BINARIES  # type: ignore


class UnearthTimeoutContractTests(unittest.TestCase):
    FILE_COUNT = 36_000

    @classmethod
    def setUpClass(cls) -> None:
        cls._temporary = tempfile.TemporaryDirectory(prefix="fsx-unearth-deadline-")
        cls.addClassCleanup(cls._temporary.cleanup)
        cls.root = Path(cls._temporary.name)
        cls.search_root = cls.root / "fixture"
        cls.search_root.mkdir()
        cls.expected = set()
        seed = cls.root / "empty-seed"
        seed.touch()
        # A 64-batch result queue, stdout buffer and pipe cannot contain this
        # entire fixture. Hardlinks supply directory entries without file data.
        for number in range(cls.FILE_COUNT):
            path = cls.search_root / f"needle-fixture-{number:05d}-{'x' * 112}"
            os.link(seed, path)
            cls.expected.add(str(path))
        cls.binary = BINARIES["unearth"]().resolve()

    def setUp(self) -> None:
        self._environment = tempfile.TemporaryDirectory(
            prefix="environment-", dir=self.root
        )
        self.addCleanup(self._environment.cleanup)
        private = Path(self._environment.name)
        self.env = os.environ.copy()
        for key in tuple(self.env):
            if key.startswith(("FSX_", "UNEARTH_")):
                self.env.pop(key)
        self.env.update(
            {
                "HOME": str(private / "home"),
                "XDG_CONFIG_HOME": str(private / "config"),
                "XDG_CACHE_HOME": str(private / "cache"),
                "XDG_STATE_HOME": str(private / "state"),
                "XDG_DATA_HOME": str(private / "data"),
                "XDG_RUNTIME_DIR": str(private / "runtime"),
                "FSX_INDEX_DB": str(private / "index" / "must-not-exist.db"),
                "LC_ALL": "C",
                "LANG": "C",
                "TZ": "UTC",
                "TERM": "xterm-256color",
                "NO_COLOR": "1",
            }
        )

    def command(self, mode: str = "standard", extra: tuple[str, ...] = ()) -> list[str]:
        patterns = {
            "standard": ["needle", str(self.search_root)],
            "full": ["--full", "needle", str(self.search_root)],
            "contains-all": [
                "--contains-all", "needle", "fixture", "--path", str(self.search_root),
            ],
        }[mode]
        return [
            str(self.binary), "--live", "--threads", "1", "--color=never",
            *extra, *patterns,
        ]

    def assert_no_database(self) -> None:
        private = Path(self._environment.name)
        self.assertFalse((private / "index" / "must-not-exist.db").exists())
        self.assertEqual(list(private.rglob("*.db")), [])

    @staticmethod
    def reap(process: subprocess.Popen) -> None:
        if process.poll() is None:
            process.kill()
        process.wait(timeout=5)
        for stream in (process.stdin, process.stdout, process.stderr):
            if stream is not None:
                stream.close()

    def delayed_consumer(
        self, *, hold_until: float, extra: tuple[str, ...] = ()
    ) -> tuple[int, str, str, float]:
        started = time.monotonic()
        process = subprocess.Popen(
            self.command(extra=extra), cwd=self.root, env=self.env,
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            start_new_session=True,
        )
        self.addCleanup(self.reap, process)
        self.assertIsNotNone(process.stdout)
        ready, _, _ = select.select([process.stdout], [], [], 4)
        self.assertTrue(ready, "search did not produce output before the readiness deadline")
        self.assertIsNone(process.poll(), "search exited before stdout backpressure")
        # Deliberately do not consume stdout. The walker cannot finish while
        # the bounded result channel and stdout pipe remain full.
        remaining = hold_until - (time.monotonic() - started)
        if remaining > 0:
            time.sleep(remaining)
        self.assertIsNone(process.poll(), "fixture did not keep the search blocked")
        output, error = process.communicate(timeout=15)
        return (
            process.returncode, output.decode(), error.decode(),
            time.monotonic() - started,
        )

    def test_default_search_finishes_all_matches_after_former_six_second_deadline(self) -> None:
        status, output, error, elapsed = self.delayed_consumer(hold_until=6.4)
        self.assertGreaterEqual(elapsed, 6.4)
        self.assertEqual(status, 0, error)
        self.assertEqual(error, "")
        lines = output.splitlines()
        self.assertEqual(len(lines), self.FILE_COUNT)
        self.assertEqual(set(lines), self.expected)
        self.assert_no_database()

    def test_explicit_finite_deadline_still_returns_partial_results_and_failure(self) -> None:
        status, output, error, _elapsed = self.delayed_consumer(
            hold_until=1.3, extra=("--timeout", "1s")
        )
        self.assertEqual(status, 1, error)
        self.assertIn("unearth: search timed out; results are incomplete", error)
        lines = output.splitlines()
        self.assertGreater(len(lines), 0)
        self.assertLess(len(lines), self.FILE_COUNT)
        self.assertTrue(set(lines) < self.expected)
        self.assert_no_database()

    def test_explicit_zero_deadline_remains_immediate_in_all_live_modes(self) -> None:
        for mode in ("standard", "full", "contains-all"):
            with self.subTest(mode=mode):
                result = subprocess.run(
                    self.command(mode, ("--timeout", "0")), cwd=self.root,
                    env=self.env, stdin=subprocess.DEVNULL,
                    capture_output=True, text=True, timeout=5,
                )
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertEqual(result.stdout, "")
                self.assertIn("unearth: search timed out; results are incomplete", result.stderr)
        self.assert_no_database()

    def test_ctrl_c_promptly_stops_foreground_terminal_search_in_all_live_modes(self) -> None:
        def controlling_terminal() -> None:
            fcntl.ioctl(0, termios.TIOCSCTTY, 0)
            os.tcsetpgrp(0, os.getpgrp())

        for mode in ("standard", "full", "contains-all"):
            with self.subTest(mode=mode):
                master, slave = pty.openpty()
                process = None
                try:
                    attributes = termios.tcgetattr(slave)
                    attributes[3] |= termios.ISIG
                    attributes[6][termios.VINTR] = b"\x03"
                    termios.tcsetattr(slave, termios.TCSANOW, attributes)
                    process = subprocess.Popen(
                        self.command(mode), cwd=self.root, env=self.env,
                        stdin=slave, stdout=slave, stderr=slave,
                        start_new_session=True, preexec_fn=controlling_terminal,
                    )
                    os.close(slave)
                    slave = -1
                    ready, _, _ = select.select([master], [], [], 4)
                    self.assertTrue(ready, f"{mode} search did not produce terminal output")
                    self.assertIsNone(process.poll(), "search completed before cancellation")
                    started = time.monotonic()
                    # This is the actual terminal interrupt character, not a
                    # direct kill or a synthetic cancellation API.
                    self.assertEqual(os.write(master, b"\x03"), 1)
                    status = process.wait(timeout=2)
                    elapsed = time.monotonic() - started
                    self.assertEqual(status, -signal.SIGINT)
                    self.assertLess(elapsed, 2)
                finally:
                    if process is not None:
                        self.reap(process)
                    os.close(master)
                    if slave != -1:
                        os.close(slave)
        self.assert_no_database()


if __name__ == "__main__":
    unittest.main()
