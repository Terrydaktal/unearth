"""PKG-IDENTITY: check independently built binaries, not dependency metadata."""

import json
from pathlib import Path
import subprocess
import sys
import tomllib


def test(directory: Path) -> None:
    project = Path(__file__).resolve().parents[1]
    expected = subprocess.check_output(["git", "-C", project, "rev-parse", "HEAD"], text=True).strip()
    version = tomllib.loads((project / "Cargo.toml").read_text())["package"]["version"]
    for binary, package in (("unearth", "unearth"), ("fsxd", "fsxd"), ("unearthd", "unearth")):
        payload = json.loads(subprocess.check_output([(directory / binary).resolve(), "--build-info"], timeout=5))
        assert (payload["package"], payload["version"], payload["git_sha"]) == (package, version, expected), payload
        assert isinstance(payload["git_dirty"], bool), payload
        assert payload["target"] and payload["profile"] and payload["rustc"], payload


if __name__ == "__main__":
    test(Path(sys.argv[1]))
