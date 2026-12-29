"""PKG-IDENTITY: validate frozen version, ELF identity and application Git provenance."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile


def command(argv, **kwargs):
    return subprocess.check_output(argv, timeout=10, **kwargs)


def test(directory: Path, client_only: bool) -> None:
    project = Path(__file__).resolve().parents[1]
    git = ["git", "-C", project]
    sha = command([*git, "rev-parse", "HEAD"], text=True).strip()
    count = command([*git, "rev-list", "--count", sha], text=True).strip()
    epoch = (project / "APP-VERSION").read_text().strip()
    dirty = bool(command([*git, "status", "--porcelain=v1", "--untracked-files=normal"]))
    products = {"unearth": "unearth"}
    if not client_only:
        products.update(fsxd="fsxd", unearthd="unearth")
    versions = set()
    with tempfile.TemporaryDirectory(prefix="unearth-identity-") as private:
        for name, package in products.items():
            binary = (directory / name).resolve(strict=True)
            context = {"text": True, "cwd": private, "env": {"HOME": private, "PATH": "/nonexistent"}}
            info = json.loads(command([binary, "--build-info"], **context))
            version = info["version"]
            assert re.fullmatch(re.escape(f"{epoch}.{count}-") + r"(0|[1-9][0-9]*)", version), info
            assert (info["package"], info["git_sha"], info["git_dirty"]) == (package, sha, dirty), info
            assert info["target"] and info["profile"] == "release" and info["rustc"], info
            for option in ("--version", "-V"):
                assert command([binary, option], **context) == f"{name} {version}\n"
            # Use a separate output ELF: objcopy without an output can rewrite its input.
            section = Path(private) / "identity"
            command(["objcopy", "--dump-section", f".program_metadata={section}", binary,
                     Path(private) / "inspection.elf"], env={**os.environ, "LC_ALL": "C"})
            assert section.read_bytes() == f"PROGRAM-METADATA-V1\n{name}\n{version}\nnone\n".encode(), name
            section.unlink()
            versions.add(version)
    assert len(versions) == 1, f"products from a single Cargo build disagree: {versions}"
    print(f"verified {', '.join(products)} at {sha[:12]}: {versions.pop()}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--client-only", action="store_true")
    args = parser.parse_args()
    test(args.directory, args.client_only)
