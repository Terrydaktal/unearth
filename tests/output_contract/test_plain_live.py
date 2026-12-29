import os
import tempfile
import unittest
from pathlib import Path

try:
    from .harness import run_tool
except ImportError:
    from harness import run_tool


class PlainLiveTests(unittest.TestCase):
    def test_dense_search_flushes_complete_and_partial_batches(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            expected = []
            for index in range(12):
                directory = root / str(index)
                directory.mkdir()
                for number in range(701 if index == 0 else 11):
                    path = directory / (f"{number:04d}-" + "x" * 96 + ".txt")
                    path.touch()
                    expected.append(str(path))
                special = directory / "tab\tname.txt"
                special.touch()
                expected.append(str(special))
            flags = ["--live", "--threads", "4", "-f", "--color=never"]
            streamed = run_tool("unearth", [*flags, "*.txt", root])
            ordered = run_tool("unearth", [*flags, "--path", root, "*.txt"])
            self.assertEqual(streamed.returncode, 0, streamed.stderr)
            self.assertEqual(ordered.returncode, 0, ordered.stderr)
            rows = [path.replace("\t", "\\t") for path in sorted(expected)]
            self.assertCountEqual(streamed.stdout.splitlines(), rows)
            self.assertEqual(ordered.stdout, "".join(row + "\n" for row in rows))

    def test_parallel_matches_serial_search(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for i in range(20):
                directory = root / f"sub{i}"
                directory.mkdir()
                (directory / "example.TXT").touch()
            for name in ["a.txt", "a\t.txt", "a\n.txt", ".hidden.txt", "\u212a.txt",
                         "k.txt", os.fsdecode(b"bad\xff.txt")]:
                (root / name).touch()
            (root / "linked.txt").symlink_to(root / "sub1")
            (root / "broken").symlink_to(root / "missing")
            for pattern, flags in [
                ("*", []), ("*.txt", ["-f"]), ("*.txt", ["--case-sensitive"]),
                ("sub*", ["-d"]), ("k", []), ("^k\\.txt$", ["-r"]),
                ("^a.*txt$", ["-r"]), ("*", ["--hidden", "--no-recurse"]),
            ]:
                for sorted_output in [True, False]:
                    with self.subTest(pattern=pattern, flags=flags, sorted=sorted_output):
                        args = ["--live", "--color=never", *flags]
                        args += ["--path", root, pattern] if sorted_output else [pattern, root]
                        serial = run_tool("unearth", ["--threads", "1", *args])
                        parallel = run_tool("unearth", ["--threads", "4", *args])
                        self.assertEqual(serial.returncode, 0, serial.stderr)
                        self.assertEqual(parallel.returncode, 0, parallel.stderr)
                        self.assertTrue(serial.stdout)
                        if sorted_output:
                            self.assertEqual(serial.stdout, parallel.stdout)
                        else:
                            self.assertCountEqual(serial.stdout.splitlines(), parallel.stdout.splitlines())
