"""Black-box fixture and release artifact selection; no sibling repositories required."""
from __future__ import annotations

import os
import re
import subprocess
import tempfile
from dataclasses import dataclass
from pathlib import Path


def _binary():
    default = Path(__file__).resolve().parents[2] / "target" / "release" / "unearth"
    local = os.environ.get("UNEARTH_BIN")
    shared = os.environ.get("FSX_UNEARTH_BIN")
    if local and shared and Path(local).resolve() != Path(shared).resolve():
        raise ValueError("conflicting unearth test binaries: UNEARTH_BIN and FSX_UNEARTH_BIN")
    chosen = Path(local or shared or default).resolve()
    if not chosen.is_file() or not os.access(chosen, os.X_OK):
        raise FileNotFoundError(f"build release unearth or set UNEARTH_BIN: {chosen}")
    return chosen


BINARIES = {"unearth": _binary}


def run_tool(name, args, *, cwd=None, env=None, timeout=20):
    with tempfile.TemporaryDirectory(prefix="unearth-cli-env-") as temp:
        sandbox = Path(temp)
        settings = {
            "PATH": os.defpath, "HOME": temp,
            "XDG_CACHE_HOME": str(sandbox / "cache"), "XDG_STATE_HOME": str(sandbox / "state"),
            "XDG_CONFIG_HOME": str(sandbox / "config"), "XDG_DATA_HOME": str(sandbox / "data"),
            "XDG_RUNTIME_DIR": str(sandbox / "run"), "LC_ALL": "C", "LANG": "C", "TZ": "UTC",
            "COLUMNS": "120", "LINES": "40", "TERM": "xterm-256color",
            **(env or {}),
        }
        result = subprocess.run(
            [BINARIES[name](), *args], cwd=cwd or temp, env=settings, stdin=subprocess.DEVNULL,
            capture_output=True, text=True, timeout=timeout, check=False,
        )
        return CommandResult(result.returncode, result.stdout, result.stderr)



ANSI_RE = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
OSC_RE = re.compile(r"\x1b\].*?(?:\x1b\\|\x07)")


def strip_terminal_controls(text: str) -> str:
    """Remove ANSI and OSC sequences for semantic assertions."""

    return OSC_RE.sub("", ANSI_RE.sub("", text))


def osc8_links(text: str) -> list[tuple[str, str]]:
    """Return ``(uri, label)`` pairs from OSC 8 hyperlinks."""

    links: list[tuple[str, str]] = []
    pattern = re.compile(r"\x1b\]8;;([^\x07\x1b]*)(?:\x07|\x1b\\)(.*?)(?:\x1b\]8;;(?:\x07|\x1b\\))")
    for match in pattern.finditer(text):
        links.append((match.group(1), strip_terminal_controls(match.group(2))))
    return links


@dataclass(frozen=True)
class CommandResult:
    returncode: int
    stdout: str
    stderr: str

    @property
    def combined(self) -> str:
        return f"{self.stdout}\n{self.stderr}".strip()

    @property
    def plain(self) -> str:
        return strip_terminal_controls(self.combined)


class Fixture:
    """A private filesystem fixture with independent path/type/time expectations."""

    def __init__(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="fsx-output-contract-")
        self.root = Path(self._tmp.name)
        self.src = self.root / "src"

    def close(self) -> None:
        self._tmp.cleanup()

    def __enter__(self) -> "Fixture":
        return self

    def __exit__(self, *_args: object) -> None:
        self.close()

    def write(self, relative: str, content: str = "x\n", *, executable: bool = False) -> Path:
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
        if executable:
            path.chmod(0o755)
        return path

    def mkdir(self, relative: str) -> Path:
        path = self.root / relative
        path.mkdir(parents=True, exist_ok=True)
        return path

    def symlink(self, relative: str, target: str) -> Path:
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.symlink_to(target)
        return path

    def hardlink(self, relative: str, target: str) -> Path:
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        os.link(self.root / target, path)
        return path

    def mtime(self, relative: str, timestamp: int) -> None:
        path = self.root / relative
        os.utime(path, (timestamp, timestamp), follow_symlinks=False)

    def populate(self) -> None:
        """Create the common fixture used by semantic output tests."""

        self.mkdir("src/empty")
        self.mkdir("src/sub/deep")
        self.write("src/a.txt", "alpha\n")
        self.write("src/sub/b.txt", "bravo\n")
        self.write("src/run.sh", "#!/bin/sh\n", executable=True)
        self.write("src/.hidden", "hidden\n")
        self.write("src/space name.txt", "space\n")
        self.write("src/leading-dash", "dash\n")
        self.symlink("src/link", "a.txt")
        self.symlink("src/dir-link", "sub")
        self.symlink("src/dangling", "missing-target")
        self.hardlink("src/sub/a-hardlink.txt", "src/a.txt")
        self.mtime("src/a.txt", 1_700_000_000)
        self.mtime("src/sub/b.txt", 1_700_000_100)
        self.mtime("src/run.sh", 1_700_000_200)


def output_lines(result: CommandResult) -> list[str]:
    return [line for line in result.plain.splitlines() if line.strip()]
