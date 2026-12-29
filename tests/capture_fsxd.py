"""CAPTURE-SAFETY: collect from a private child without attaching a debugger."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


class CaptureTests(unittest.TestCase):
    def test_private_capture_and_existing_directory_refusal(self):
        script = Path(__file__).resolve().parents[1] / "tools/build/capture-fsxd.sh"
        with tempfile.TemporaryDirectory(prefix="unearth-capture-") as tmp:
            base = Path(tmp)
            helpers = base / "bin"
            helpers.mkdir()
            for tool in ("bash", "mkdir", "cp", "tr", "date"):
                (helpers / tool).symlink_to(Path(shutil.which(tool)).resolve(strict=True))
            # Only expose essential tools; never attach to other programs or
            # query the host's coredump service as a side effect of this test.
            env = {"PATH": str(helpers), "HOME": tmp, "LC_ALL": "C"}
            output = base / "report with spaces"
            with subprocess.Popen(["sleep", "60"]) as child:
                try:
                    cmd = [script, str(child.pid), output]
                    subprocess.run(cmd, check=True, env=env, capture_output=True, timeout=5)
                    self.assertEqual(output.stat().st_mode & 0o777, 0o700)
                    self.assertIn(f"Pid:\t{child.pid}\n", (output / "proc-status").read_text())
                    self.assertIn("sleep 60", (output / "cmdline").read_text())
                    self.assertIn("gdb unavailable", (output / "gdb-threads.txt").read_text())
                    sentinel = output / "README"
                    sentinel.write_text("untouched")
                    self.assertNotEqual(subprocess.run(cmd, env=env, capture_output=True, timeout=5).returncode, 0)
                    self.assertEqual(sentinel.read_text(), "untouched")
                    link = base / "symlink"
                    link.symlink_to(output)
                    self.assertNotEqual(subprocess.run([*cmd[:2], link], env=env, capture_output=True, timeout=5).returncode, 0)
                    self.assertEqual(sentinel.read_text(), "untouched")
                finally:
                    child.terminate()


if __name__ == "__main__":
    unittest.main()
