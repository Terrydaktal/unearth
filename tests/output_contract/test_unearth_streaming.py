"""Sparse live results must be visible before the rest of a scan finishes.

UNEARTH-STREAM-FIRST and UNEARTH-STREAM-SPARSE exercise the production binary,
including plain pipes and the coloured/classified/hyperlinked terminal path.
An external Linux readdir64 shim only orders and pauses our three authentic
fixture entries. It neither changes the executable nor injects application hooks.
"""

from __future__ import annotations

import errno
import fcntl
import os
import pty
import select
import shutil
import subprocess
import tempfile
import termios
import time
import unittest
from pathlib import Path

try:
    from .harness import BINARIES, osc8_links, strip_terminal_controls
except ImportError:  # unittest discover -s tests/output_contract
    from harness import BINARIES, osc8_links, strip_terminal_controls  # type: ignore


READDIR_SHIM = r"""
#define _GNU_SOURCE
#include <dirent.h>
#include <dlfcn.h>
#include <errno.h>
#include <limits.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static struct dirent64 *(*real_readdir64)(DIR *);
static const char *fixture;
static int notify_fd, release_fd;
static struct dirent64 entries[8];
static size_t count, position;
static int loaded;

static int descriptor(const char *key) {
    const char *text = getenv(key);
    char *end = NULL;
    long value = text ? strtol(text, &end, 10) : -1;
    if (!text || !*text || !end || *end || value < 0 || value > INT_MAX) _exit(90);
    return (int)value;
}

__attribute__((constructor)) static void initialize(void) {
    real_readdir64 = dlsym(RTLD_NEXT, "readdir64");
    fixture = getenv("FSX_TEST_STREAM_DIRECTORY");
    if (!real_readdir64 || !fixture) _exit(91);
    notify_fd = descriptor("FSX_TEST_STREAM_NOTIFY_FD");
    release_fd = descriptor("FSX_TEST_STREAM_RELEASE_FD");
}

static int compare(const void *left, const void *right) {
    return strcmp(((const struct dirent64 *)left)->d_name,
                  ((const struct dirent64 *)right)->d_name);
}

static void checkpoint(char stage) {
    ssize_t result;
    do { result = write(notify_fd, &stage, 1); } while (result < 0 && errno == EINTR);
    if (result != 1) _exit(92);
    char release;
    do { result = read(release_fd, &release, 1); } while (result < 0 && errno == EINTR);
    if (result != 1 || release != stage) _exit(93);
}

struct dirent64 *readdir64(DIR *directory) {
    char descriptor_path[64], path[PATH_MAX];
    int fd = dirfd(directory);
    /* No stdio calls or filesystem writes occur inside the interposer. */
    const char prefix[] = "/proc/self/fd/";
    memcpy(descriptor_path, prefix, sizeof(prefix) - 1);
    size_t length = sizeof(prefix) - 1;
    char digits[16];
    size_t digits_length = 0;
    if (fd < 0) return real_readdir64(directory);
    do { digits[digits_length++] = (char)('0' + fd % 10); fd /= 10; } while (fd);
    while (digits_length) descriptor_path[length++] = digits[--digits_length];
    descriptor_path[length] = '\0';
    ssize_t path_length = readlink(descriptor_path, path, sizeof(path) - 1);
    if (path_length < 0) return real_readdir64(directory);
    path[path_length] = '\0';
    if (strcmp(path, fixture)) return real_readdir64(directory);
    if (!loaded) {
        struct dirent64 *entry;
        while ((entry = real_readdir64(directory))) {
            if (count == 8 || entry->d_reclen > sizeof(entries[0])) _exit(94);
            memset(&entries[count], 0, sizeof(entries[0]));
            memcpy(&entries[count++], entry, entry->d_reclen);
        }
        if (count != 5) _exit(95); /* '.', '..', and three real needle files. */
        qsort(entries, count, sizeof(entries[0]), compare);
        loaded = 1;
    }
    if (position == count) { errno = 0; return NULL; }
    struct dirent64 *entry = &entries[position++];
    if (!strcmp(entry->d_name, "needle-2")) checkpoint('2');
    if (!strcmp(entry->d_name, "needle-3")) checkpoint('3');
    return entry;
}
"""


class UnearthStreamingContractTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._build = tempfile.TemporaryDirectory(prefix="fsx-stream-shim-")
        cls.addClassCleanup(cls._build.cleanup)
        compiler = shutil.which("cc")
        if compiler is None:
            raise RuntimeError("sparse live release regressions require the Linux C compiler (cc)")
        directory = Path(cls._build.name)
        source = directory / "readdir-shim.c"
        source.write_text(READDIR_SHIM)
        cls.shim = directory / "readdir-shim.so"
        result = subprocess.run(
            [compiler, "-shared", "-fPIC", "-O2", "-Wall", "-Wextra", "-Werror",
             "-o", str(cls.shim), str(source), "-ldl"],
            capture_output=True, text=True, timeout=20,
        )
        if result.returncode:
            raise RuntimeError(f"could not compile external readdir fixture: {result.stderr}")
        cls.binary = BINARIES["unearth"]().resolve()

    def setUp(self) -> None:
        self._temporary = tempfile.TemporaryDirectory(prefix="fsx-sparse-search-")
        self.addCleanup(self._temporary.cleanup)
        self.root = Path(self._temporary.name)
        self.fixture = self.root / "fixture"
        self.fixture.mkdir()
        self.paths = [self.fixture / f"needle-{number}" for number in range(1, 4)]
        for path in self.paths:
            path.write_text("fixture\n")
            path.chmod(0o755)
        self.env = os.environ.copy()
        for key in tuple(self.env):
            if key.startswith(("FSX_", "UNEARTH_")) or key in ("LD_PRELOAD", "NO_COLOR"):
                self.env.pop(key)
        self.env.update({
            "HOME": str(self.root / "home"),
            "XDG_CACHE_HOME": str(self.root / "cache"),
            "XDG_CONFIG_HOME": str(self.root / "config"),
            "XDG_STATE_HOME": str(self.root / "state"),
            "XDG_DATA_HOME": str(self.root / "data"),
            "XDG_RUNTIME_DIR": str(self.root / "runtime"),
            "FSX_INDEX_DB": str(self.root / "index" / "must-not-exist.db"),
            "LC_ALL": "C", "LANG": "C", "TZ": "UTC", "TERM": "xterm-256color",
            "LS_COLORS": "ex=01;32:fi=00:di=01;34:ln=01;36",
            "LD_PRELOAD": str(self.shim),
            "FSX_TEST_STREAM_DIRECTORY": str(self.fixture),
        })

    @staticmethod
    def read_ready(fd: int, limit: int, timeout: float, reason: str) -> bytes:
        ready, _, _ = select.select([fd], [], [], timeout)
        if not ready:
            raise AssertionError(reason)
        try:
            data = os.read(fd, limit)
        except OSError as error:
            if error.errno == errno.EIO:
                data = b""
            else:
                raise
        if not data:
            raise AssertionError(f"unexpected EOF: {reason}")
        return data

    def exercise_sparse_results(self, *, styled: bool, terminal: bool) -> None:
        notify_read, notify_write = os.pipe()
        release_read, release_write = os.pipe()
        descriptors = {notify_read, notify_write, release_read, release_write}
        process = None
        master = slave = None
        try:
            self.env["FSX_TEST_STREAM_NOTIFY_FD"] = str(notify_write)
            self.env["FSX_TEST_STREAM_RELEASE_FD"] = str(release_read)
            options = (["-F", "--color=always", "--classify", "--hyperlink", "--highlight-match"]
                       if styled else ["--color=never"])
            if terminal:
                master, slave = pty.openpty()
                descriptors.update((master, slave))

            def controlling_terminal() -> None:
                fcntl.ioctl(0, termios.TIOCSCTTY, 0)
                os.tcsetpgrp(0, os.getpgrp())

            process = subprocess.Popen(
                [str(self.binary), "--live", "--threads", "1", *options,
                 "needle", str(self.fixture)],
                cwd=self.root, env=self.env,
                stdin=slave if terminal else subprocess.DEVNULL,
                stdout=slave if terminal else subprocess.PIPE, stderr=subprocess.PIPE,
                start_new_session=True,
                preexec_fn=controlling_terminal if terminal else None,
                pass_fds=(notify_write, release_read),
            )
            for descriptor in (notify_write, release_read, slave):
                if descriptor is not None:
                    os.close(descriptor)
                    descriptors.remove(descriptor)
            output_fd = master if terminal else process.stdout.fileno()
            collected = bytearray()
            pending = bytearray()
            for number, stage in ((1, b"2"), (2, b"3")):
                observed = self.read_ready(
                    notify_read, 1, 4, f"walker did not reach held stage {stage!r}"
                )
                self.assertEqual(observed, stage)
                self.assertIsNone(process.poll(), "search finished before sparse-result assertion")
                deadline = time.monotonic() + 1
                while b"\n" not in pending:
                    chunk = self.read_ready(
                        output_fd, 64 * 1024, max(0, deadline - time.monotonic()),
                        f"result {number} was buffered while the remaining traversal was held open",
                    )
                    pending.extend(chunk)
                    collected.extend(chunk)
                line, _, rest = pending.partition(b"\n")
                pending = bytearray(rest)
                text = line.decode().removesuffix("\r")
                expected = str(self.paths[number - 1]) + ("*" if styled else "")
                self.assertEqual(strip_terminal_controls(text), expected)
                if styled:
                    self.assertIn("\x1b[", text, "sparse streaming lost colour formatting")
                    links = osc8_links(text)
                    path = self.paths[number - 1]
                    self.assertEqual(links, [
                        (self.fixture.as_uri() + "/?select=" + str(path), str(self.fixture) + "/"),
                        (path.as_uri(), path.name + "*"),
                    ])
                self.assertIsNone(process.poll(), "result was only printed after scan completion")
                # The second sparse match arrives after the short batch period;
                # it must not wait for a third match or for directory EOF.
                time.sleep(0.25)
                self.assertEqual(os.write(release_write, stage), 1)

            if terminal:
                deadline = time.monotonic() + 4
                while process.poll() is None:
                    ready, _, _ = select.select([output_fd], [], [], 0.05)
                    if ready:
                        try:
                            chunk = os.read(output_fd, 64 * 1024)
                        except OSError as error:
                            if error.errno != errno.EIO:
                                raise
                            break
                        if chunk:
                            collected.extend(chunk)
                    self.assertLess(time.monotonic(), deadline, "released search did not finish")
                process.wait(timeout=2)
                # Drain output already queued before the process exited.
                while select.select([output_fd], [], [], 0)[0]:
                    try:
                        chunk = os.read(output_fd, 64 * 1024)
                    except OSError as error:
                        if error.errno == errno.EIO:
                            break
                        raise
                    if not chunk:
                        break
                    collected.extend(chunk)
                error = process.stderr.read().decode()
            else:
                output, stderr = process.communicate(timeout=5)
                collected.extend(output)
                error = stderr.decode()
            self.assertEqual(process.returncode, 0, error)
            self.assertEqual(error, "")
            lines = strip_terminal_controls(collected.decode()).splitlines()
            expected = [str(path) + ("*" if styled else "") for path in self.paths]
            self.assertEqual(lines, expected)
            self.assertEqual(list(self.root.rglob("*.db")), [])
            self.assertEqual([path.read_text() for path in self.paths], ["fixture\n"] * 3)
        finally:
            if process is not None:
                if process.poll() is None:
                    process.kill()
                process.wait(timeout=5)
                for stream in (process.stdout, process.stderr):
                    if stream is not None:
                        stream.close()
            for descriptor in descriptors:
                os.close(descriptor)

    def test_plain_sparse_first_and_later_results_arrive_before_completion(self) -> None:
        self.exercise_sparse_results(styled=False, terminal=False)

    def test_f_style_sparse_results_keep_colour_classifiers_and_hyperlinks(self) -> None:
        self.exercise_sparse_results(styled=True, terminal=False)

    def test_terminal_f_style_sparse_results_arrive_before_completion(self) -> None:
        self.exercise_sparse_results(styled=True, terminal=True)


if __name__ == "__main__":
    unittest.main()
